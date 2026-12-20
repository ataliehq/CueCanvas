use std::{
    collections::{BTreeSet, VecDeque},
    fs, io,
    path::PathBuf,
};

use cuecanvas_model::{Actor, ProjectPackage};
use cuecanvas_protocol::RuntimeEvent;
use serde_json::json;
use uuid::Uuid;

use super::{RuntimeState, SharedRuntimeState};

pub(super) const SNAPSHOT: &str = "latest.runtime.json";

#[derive(Debug, Default)]
pub(super) struct Queue {
    pending: VecDeque<Job>,
    worker: Option<tokio::task::JoinHandle<()>>,
    failed: BTreeSet<PathBuf>,
    generation: u64,
}

#[derive(Debug)]
struct Job {
    package: PathBuf,
    project: ProjectPackage,
    revision: u64,
    generation: u64,
}

pub(super) fn package_changed(state: &mut RuntimeState) {
    selection_changed(state, false);
}

pub(super) fn selection_changed(state: &mut RuntimeState, restored: bool) {
    state.recovery = None;
    state.autosave.generation += 1;
    let revision = state
        .project
        .run_sessions
        .first()
        .map(|run| run.revisions.runtime_revision)
        .unwrap_or_default();
    let _ = state.event_tx.send(RuntimeEvent::AutosaveChanged {
        source: Actor::System,
        revision,
        payload: json!({"status": "ready", "packageDir": state.package_dir, "restored": restored}),
    });
}

pub(super) fn schedule(shared: &SharedRuntimeState, state: &mut RuntimeState, revision: u64) {
    let Some(package) = &state.package_dir else {
        return;
    };
    state.recovery = None;
    let queue = &mut state.autosave;
    // Only the latest pending edit per package needs a write. A job already
    // writing finishes first, so an older snapshot never overtakes a newer one.
    queue.pending.retain(|job| &job.package != package);
    queue.pending.push_back(Job {
        package: package.clone(),
        project: state.project.clone(),
        revision,
        generation: queue.generation,
    });
    if queue.worker.is_none() {
        queue.worker = Some(tokio::spawn(drain(shared.clone())));
    }
}

/// Call after the HTTP server has stopped accepting and processing edits.
pub async fn finish_autosaves(shared: &SharedRuntimeState) -> io::Result<()> {
    let worker = shared.lock().await.autosave.worker.take();
    if let Some(worker) = worker {
        worker.await.map_err(io::Error::other)?;
    }
    if !shared.lock().await.autosave.failed.is_empty() {
        return Err(io::Error::other("Could not save all recovery snapshots"));
    }
    Ok(())
}

async fn drain(shared: SharedRuntimeState) {
    loop {
        let job = {
            let mut state = shared.lock().await;
            let Some(job) = state.autosave.pending.pop_front() else {
                state.autosave.worker = None;
                return;
            };
            job
        };
        let Job {
            package,
            project,
            revision,
            generation,
        } = job;
        let path = package.clone();
        let saved = matches!(
            tokio::task::spawn_blocking(move || write_snapshot(path, &project)).await,
            Ok(Ok(()))
        );
        let mut state = shared.lock().await;
        if saved {
            state.autosave.failed.remove(&package);
        } else {
            state.autosave.failed.insert(package.clone());
        }
        if generation != state.autosave.generation || !state.autosave.pending.is_empty() {
            continue;
        }
        let _ = state.event_tx.send(RuntimeEvent::AutosaveChanged {
            source: Actor::System,
            revision,
            payload: json!({
                "status": if saved { "saved" } else { "failed" },
                "packageDir": package,
            }),
        });
        if !saved {
            let _ = state.event_tx.send(RuntimeEvent::RuntimeError {
                source: Actor::System,
                revision,
                message: "Autosave failed. Save a copy to a writable location.".into(),
            });
        }
    }
}

fn write_snapshot(package: PathBuf, project: &ProjectPackage) -> io::Result<()> {
    if fs::symlink_metadata(&package)?.file_type().is_symlink() {
        return Err(io::Error::other("Linked package"));
    }
    let dir = package.join("autosave");
    if let Err(error) = fs::create_dir(&dir) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    if !fs::symlink_metadata(&dir)?.is_dir() {
        return Err(io::Error::other("Invalid autosave directory"));
    }
    let tmp = dir.join(format!("runtime-{}.tmp", Uuid::new_v4()));
    let bytes = serde_json::to_vec(project)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let result = (|| {
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, dir.join(SNAPSHOT))
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RuntimeTokens, state_with_tokens};
    use cuecanvas_project::{load_project_package, save_project_package};

    async fn completion(
        events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    ) -> (u64, String) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let RuntimeEvent::AutosaveChanged {
                    revision, payload, ..
                } = events.recv().await.unwrap()
                {
                    return (revision, payload["status"].as_str().unwrap().to_owned());
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn latest_edit_wins_without_overwriting_manual_save() {
        let shared = state_with_tokens(RuntimeTokens::for_tests());
        let path = std::env::temp_dir().join(format!("{}.cuecanvas", Uuid::new_v4()));
        let mut state = shared.lock().await;
        let mut events = state.event_tx.subscribe();
        let manual = state.project.clone();
        save_project_package(&path, &manual).unwrap();
        state.package_dir = Some(path.clone());
        for revision in 2..=10 {
            state.project.show_definitions[0].revision = revision;
            schedule(&shared, &mut state, revision);
        }
        assert_eq!(state.autosave.pending.len(), 1);
        let latest = state.project.clone();
        drop(state);
        finish_autosaves(&shared).await.unwrap();
        assert_eq!(completion(&mut events).await, (10, "saved".into()));
        let bytes = fs::read(path.join("autosave").join(SNAPSHOT)).unwrap();
        assert_eq!(
            serde_json::from_slice::<ProjectPackage>(&bytes).unwrap(),
            latest
        );
        assert_eq!(load_project_package(&path).unwrap(), manual);
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn reports_failure_and_recovers_on_the_next_edit() {
        let shared = state_with_tokens(RuntimeTokens::for_tests());
        let path = std::env::temp_dir().join(format!("{}.cuecanvas", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("autosave"), "existing file").unwrap();
        let mut state = shared.lock().await;
        let mut events = state.event_tx.subscribe();
        state.package_dir = Some(path.clone());
        schedule(&shared, &mut state, 1);
        drop(state);
        assert!(finish_autosaves(&shared).await.is_err());
        assert_eq!(completion(&mut events).await, (1, "failed".into()));
        assert!(matches!(
            events.try_recv(),
            Ok(RuntimeEvent::RuntimeError { .. })
        ));
        assert_eq!(
            fs::read_to_string(path.join("autosave")).unwrap(),
            "existing file"
        );
        fs::remove_file(path.join("autosave")).unwrap();
        schedule(&shared, &mut *shared.lock().await, 2);
        finish_autosaves(&shared).await.unwrap();
        assert_eq!(completion(&mut events).await, (2, "saved".into()));
        fs::remove_dir_all(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_through_a_linked_autosave_directory() {
        let path = std::env::temp_dir().join(format!("{}.cuecanvas", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        std::os::unix::fs::symlink(&path, path.join("autosave")).unwrap();
        assert!(write_snapshot(path.clone(), &cuecanvas_engine::demo_project()).is_err());
        assert!(!path.join(SNAPSHOT).exists());
        fs::remove_dir_all(path).unwrap();
    }
}
