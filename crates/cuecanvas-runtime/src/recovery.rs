use std::fs;

use super::*;

#[derive(Debug)]
pub(super) struct Offer {
    id: String,
    modified_ms: u64,
    fallback: bool,
    project: ProjectPackage,
}

impl Offer {
    pub(super) fn read(package: &Path, saved: &ProjectPackage) -> Option<Self> {
        let dir = package.join("autosave");
        if !fs::symlink_metadata(package).ok()?.is_dir()
            || !fs::symlink_metadata(&dir).ok()?.is_dir()
        {
            return None;
        }
        let manual = fs::metadata(package.join("project.json"))
            .ok()?
            .modified()
            .ok()?;
        let latest = Self::version(&dir.join(autosave::SNAPSHOT), saved);
        let fallback = latest.is_none();
        let (project, modified) =
            latest.or_else(|| Self::version(&dir.join(autosave::PREVIOUS), saved))?;
        if modified <= manual || project == *saved {
            return None;
        }
        Some(Self {
            id: Uuid::new_v4().to_string(),
            modified_ms: modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64,
            fallback,
            project,
        })
    }

    pub(super) fn version(
        path: &Path,
        saved: &ProjectPackage,
    ) -> Option<(ProjectPackage, SystemTime)> {
        let info = fs::symlink_metadata(path).ok()?;
        if !info.is_file() {
            return None;
        }
        let project: ProjectPackage = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let run = project.run_sessions.first()?;
        let show = project.show_definitions.first()?;
        if project.format_version != saved.format_version
            || project.metadata.id != saved.metadata.id
            || run.show_definition_id != show.id
            || run.program_snapshot.as_ref().is_some_and(|program| {
                program.run_session_id != run.id
                    || program.show_definition_id != show.id
                    || program.program_revision != run.revisions.program_revision
            })
        {
            return None;
        }
        Some((project, info.modified().ok()?))
    }

    pub(super) fn summary(&self) -> Value {
        let run = &self.project.run_sessions[0];
        json!({
            "id": self.id,
            "modifiedMs": self.modified_ms,
            "fallback": self.fallback,
            "showName": self.project.show_definitions[0].name,
            "programRevision": run.revisions.program_revision,
            "operationCount": run.operation_log.len(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Selection {
    offer_id: String,
    choice: Choice,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Choice {
    Saved,
    Autosave,
}

pub(super) async fn select(
    State(shared): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(selection): Json<Selection>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    let mut state = shared.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    if state
        .recovery
        .as_ref()
        .is_none_or(|offer| offer.id != selection.offer_id)
    {
        return Err(api_error(
            StatusCode::CONFLICT,
            "This recovery choice has expired.",
        ));
    }
    let restore = matches!(selection.choice, Choice::Autosave);
    if restore {
        commands::check_live_state_policy(&state, "project.open").map_err(command_error)?;
        let offer = state.recovery.take().expect("offer checked under lock");
        state.project = offer.project;
        let run = &mut state.project.run_sessions[0];
        use cuecanvas_model::LiveState;
        if matches!(
            run.live_state,
            LiveState::LiveRunning | LiveState::LiveArmed
        ) {
            run.live_state = LiveState::Recovering;
        }
        state.command_results.clear();
        state.sync_selected_output();
    }
    autosave::selection_changed(&mut state, restore);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use cuecanvas_model::LiveState;
    use tower::ServiceExt;

    fn offer() -> Offer {
        let mut project = demo_project();
        project.metadata.name = "Recovered".into();
        project.run_sessions[0].live_state = LiveState::LiveRunning;
        Offer {
            id: "pending".into(),
            modified_ms: 1,
            fallback: false,
            project,
        }
    }

    async fn choose(state: &SharedRuntimeState, id: &str, choice: &str, token: &str) -> StatusCode {
        app(state.clone())
            .oneshot(
                Request::post("/api/recovery/select")
                    .header("x-cuecanvas-editor-token", token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"offerId":id,"choice":choice}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn only_the_editor_can_select_the_current_offer_once_outside_live() {
        let tokens = RuntimeTokens::for_tests();
        let shared = state_with_tokens(tokens.clone());
        let editor = &tokens.editor_token;
        {
            let mut state = shared.lock().await;
            state.recovery = Some(offer());
            state.project.run_sessions[0].live_state = LiveState::LiveRunning;
        }
        let before = shared.lock().await.project.clone();
        assert_eq!(
            choose(&shared, "pending", "autosave", &tokens.overlay_token).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            choose(&shared, "pending", "autosave", editor).await,
            StatusCode::CONFLICT
        );
        assert_eq!(shared.lock().await.project, before);
        shared.lock().await.project.run_sessions[0].live_state = LiveState::Setup;
        assert_eq!(
            choose(&shared, "stale", "autosave", editor).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            choose(&shared, "pending", "saved", editor).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(shared.lock().await.project.metadata, before.metadata);
        assert_eq!(
            choose(&shared, "pending", "autosave", editor).await,
            StatusCode::CONFLICT
        );
        shared.lock().await.recovery = Some(offer());
        assert_eq!(
            choose(&shared, "pending", "autosave", editor).await,
            StatusCode::NO_CONTENT
        );
        let state = shared.lock().await;
        assert_eq!(state.project.metadata.name, "Recovered");
        assert_eq!(
            state.project.run_sessions[0].live_state,
            LiveState::Recovering
        );
        assert!(state.recovery.is_none());
    }

    #[tokio::test]
    async fn opening_a_package_offers_recovery_without_replacing_the_manual_save() {
        let tokens = RuntimeTokens::for_tests();
        let shared = state_with_tokens(tokens.clone());
        let saved = demo_project();
        let package = std::env::temp_dir().join(format!("{}.cuecanvas", Uuid::new_v4()));
        save_project_package(&package, &saved).unwrap();
        fs::File::options()
            .write(true)
            .open(package.join("project.json"))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let mut state = shared.lock().await;
        state.package_dir = Some(package.clone());
        state.project.metadata.name = "Pending edits".into();
        autosave::schedule(&shared, &mut state, 1);
        drop(state);
        finish_autosaves(&shared).await.unwrap();

        let response = app(shared.clone())
            .oneshot(
                Request::post("/api/project/open")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"packageDir":package}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(shared.lock().await.project, saved);

        let response = app(shared.clone())
            .oneshot(
                Request::get("/api/recovery/candidates")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let id = body["offer"]["id"].as_str().unwrap();
        assert_eq!(
            choose(&shared, id, "autosave", &tokens.editor_token).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(shared.lock().await.project.metadata.name, "Pending edits");
        assert_eq!(load_project_package(&package).unwrap(), saved);
        fs::remove_dir_all(package).unwrap();
    }

    #[test]
    fn only_newer_matching_snapshots_are_offered() {
        let package = std::env::temp_dir().join(format!("{}.cuecanvas", Uuid::new_v4()));
        let saved = demo_project();
        save_project_package(&package, &saved).unwrap();
        let snapshot = package.join("autosave").join(autosave::SNAPSHOT);
        let mut candidate = offer().project;
        let write = |project: &ProjectPackage| {
            fs::write(&snapshot, serde_json::to_vec(project).unwrap()).unwrap();
            fs::File::options()
                .write(true)
                .open(&snapshot)
                .unwrap()
                .set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
                .unwrap();
        };
        write(&candidate);
        assert_eq!(Offer::read(&package, &saved).unwrap().project, candidate);
        fs::File::options()
            .write(true)
            .open(&snapshot)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        assert!(Offer::read(&package, &saved).is_none());
        candidate.metadata.id = "another-project".into();
        write(&candidate);
        assert!(Offer::read(&package, &saved).is_none());
        fs::write(&snapshot, "{").unwrap();
        assert!(Offer::read(&package, &saved).is_none());
        fs::remove_dir_all(package).unwrap();
    }
}
