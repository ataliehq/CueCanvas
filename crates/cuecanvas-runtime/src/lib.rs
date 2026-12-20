use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, Path as AxumPath, Query, State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderMap, Request as HttpRequest, Response, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse},
    routing::{get, post},
};
mod autosave;
pub use autosave::finish_autosaves;
mod commands;
mod recovery;

use cuecanvas_data::{DataImportReport, DataImportRequest};
use cuecanvas_engine::demo_project;
use cuecanvas_model::{
    Actor, AssetKind, ConnectionState, HealthLevel, HealthStatus, PreviewSnapshot, ProgramSnapshot,
    ProjectPackage, Stage,
};
use cuecanvas_obs::{
    BrowserSourceDesiredState, MockObsTransport, ObsConnectionRequest, ObsConnectionStatus,
    ObsSetupRequest, ObsSetupResponse, apply_real, apply_with_transport, connect_real,
    connect_with_transport, health_messages, setup_response, status_payload, verify_real,
    verify_with_transport,
};
use cuecanvas_project::{ProjectIoError, load_project_package, save_project_package};
use cuecanvas_protocol::{
    CommandEnvelope, EmergencyLivePayload, HealthResponse, PreflightState, PreviewCuePayload,
    ProjectPersistenceRequest, ProjectPersistenceResponse, RuntimeCommandEnvelope,
    RuntimeCommandResponse, RuntimeEvent, TakePayload,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

pub type SharedRuntimeState = Arc<Mutex<RuntimeState>>;

#[derive(Debug)]
pub struct RuntimeState {
    pub project: ProjectPackage,
    pub package_dir: Option<PathBuf>,
    pub tokens: RuntimeTokens,
    pub security: RuntimeSecurityConfig,
    rate_limits: BTreeMap<String, RateLimitBucket>,
    autosave: autosave::Queue,
    recovery: Option<recovery::Offer>,
    overlay_clients: usize,
    pub obs_last_response: Option<ObsSetupResponse>,
    pub event_tx: broadcast::Sender<RuntimeEvent>,
    pub command_results: BTreeMap<String, RuntimeCommandResponse>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        let (event_tx, _) = broadcast::channel(128);
        Self {
            project: demo_project(),
            package_dir: None,
            tokens: RuntimeTokens::generate(),
            security: RuntimeSecurityConfig::default(),
            rate_limits: BTreeMap::new(),
            autosave: autosave::Queue::default(),
            recovery: None,
            overlay_clients: 0,
            obs_last_response: None,
            event_tx,
            command_results: BTreeMap::new(),
        }
    }
}

impl RuntimeState {
    pub fn new(project: ProjectPackage, tokens: RuntimeTokens) -> Self {
        let (event_tx, _) = broadcast::channel(128);
        let mut state = Self {
            project,
            package_dir: None,
            tokens,
            security: RuntimeSecurityConfig::default(),
            rate_limits: BTreeMap::new(),
            autosave: autosave::Queue::default(),
            recovery: None,
            overlay_clients: 0,
            obs_last_response: None,
            event_tx,
            command_results: BTreeMap::new(),
        };
        state.sync_selected_output();
        state
    }

    fn sync_selected_output(&mut self) {
        // A saved connection or render acknowledgement belongs to the old
        // selection. Only live sockets can establish current output health.
        self.obs_last_response = None;
        if self.overlay_clients > 0 {
            mark_overlay_connected(&mut self.project);
        } else if self
            .project
            .run_sessions
            .first()
            .is_some_and(|run| run.output_connection_state != ConnectionState::Disconnected)
        {
            mark_overlay_disconnected(&mut self.project);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTokens {
    pub editor_token: String,
    pub overlay_token: String,
    pub external_input_token: Option<String>,
}

impl RuntimeTokens {
    pub fn generate() -> Self {
        Self {
            editor_token: format!("editor-{}", Uuid::new_v4()),
            overlay_token: format!("overlay-{}", Uuid::new_v4()),
            external_input_token: None,
        }
    }

    #[cfg(test)]
    fn for_tests() -> Self {
        Self {
            editor_token: "test-editor-token".to_string(),
            overlay_token: "test-overlay-token".to_string(),
            external_input_token: Some("test-external-input-token".to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSecurityConfig {
    pub external_input_enabled: bool,
    pub max_payload_bytes: usize,
    pub rate_limit_per_minute: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RateLimitBucket {
    minute: u64,
    count: u32,
}

impl Default for RuntimeSecurityConfig {
    fn default() -> Self {
        Self {
            external_input_enabled: false,
            max_payload_bytes: 1_048_576,
            rate_limit_per_minute: 240,
        }
    }
}

pub fn app(state: SharedRuntimeState) -> Router {
    let max_payload_bytes = RuntimeSecurityConfig::default().max_payload_bytes;
    Router::new()
        .route("/health", get(health))
        .route("/api/project", get(project))
        .route("/api/preflight", get(preflight))
        .route("/api/runtime/health", get(runtime_health))
        .route("/api/obs/status", get(obs_status))
        .route("/api/obs/connect", post(obs_connect))
        .route("/api/obs/apply", post(obs_apply))
        .route("/api/obs/verify", post(obs_verify))
        .route("/api/recovery/candidates", get(recovery_candidates))
        .route("/api/recovery/select", post(recovery::select))
        .route("/api/project/save", post(save_project))
        .route("/api/project/open", post(open_project))
        .route("/api/external-input/update", post(external_input_update))
        .route("/api/commands", post(command))
        .route("/api/data/import", post(import_data))
        .route("/api/live/preview/:cue_id", post(preview_cue))
        .route("/api/live/take", post(take))
        .route("/api/live/clear", post(clear))
        .route("/api/live/blackout", post(blackout))
        .route("/api/live/restore", post(restore))
        .route("/api/overlay/program/snapshot", get(program_snapshot))
        .route("/assets/:asset_id", get(asset_file))
        .route("/fonts/:font_id", get(font_file))
        .route("/editor", get(editor_index))
        .route("/editor/", get(editor_index))
        .route("/editor/*path", get(editor_asset))
        .route("/overlay/program", get(overlay_program_html))
        .route("/ws/editor", get(editor_ws))
        .route("/ws/overlay/program", get(overlay_program_ws))
        .layer(DefaultBodyLimit::max(max_payload_bytes))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            runtime_security_middleware,
        ))
        .with_state(state)
}

pub fn default_state() -> SharedRuntimeState {
    Arc::new(Mutex::new(RuntimeState::default()))
}

pub fn state_with_tokens(tokens: RuntimeTokens) -> SharedRuntimeState {
    Arc::new(Mutex::new(RuntimeState::new(demo_project(), tokens)))
}

pub fn default_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4317)
}

pub fn addr_for_port(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

async fn runtime_security_middleware(
    State(state): State<SharedRuntimeState>,
    request: HttpRequest<Body>,
    next: Next,
) -> Result<Response<Body>, (StatusCode, Json<Value>)> {
    if !valid_request_host(request.headers()) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Host header must target localhost",
        ));
    }
    if !valid_request_origin(request.headers()) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Origin header must target localhost",
        ));
    }

    let (max_payload_bytes, rate_limit_per_minute) = {
        let state = state.lock().await;
        (
            state.security.max_payload_bytes,
            state.security.rate_limit_per_minute,
        )
    };
    if payload_exceeds_limit(request.headers(), max_payload_bytes) {
        return Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request payload exceeds the runtime limit",
        ));
    }

    {
        let mut state = state.lock().await;
        apply_rate_limit(&mut state, request.headers(), rate_limit_per_minute)?;
    }

    Ok(next.run(request).await)
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        service: "cuecanvas-runtime".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthQuery {
    token: Option<String>,
    editor_token: Option<String>,
    overlay_token: Option<String>,
    external_input_token: Option<String>,
}

async fn project(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Json<ProjectPackage>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    Ok(Json(state.project.clone()))
}

async fn preflight(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Json<PreflightState>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    commands::preflight_state_for_project(&state.project)
        .map(Json)
        .map_err(command_error)
}

async fn runtime_health(State(state): State<SharedRuntimeState>) -> Json<Value> {
    let state = state.lock().await;
    let run = state.project.run_sessions.first();
    Json(json!({
        "ok": true,
        "service": "cuecanvas-runtime",
        "version": env!("CARGO_PKG_VERSION"),
        "packageDir": state.package_dir.as_ref().map(|path| path.to_string_lossy().to_string()),
        "liveState": run.map(|run| &run.live_state),
        "outputConnectionState": run.map(|run| &run.output_connection_state),
        "obsHealth": run.map(|run| &run.obs_health),
        "overlayHealth": run.map(|run| &run.overlay_health),
        "externalInputEnabled": state.security.external_input_enabled,
    }))
}

async fn obs_status(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    if let Some(response) = &state.obs_last_response {
        return Ok(Json(status_payload(response)));
    }
    let desired = desired_obs_state(&state.project, &state.tokens, &headers);
    let connection = ObsConnectionStatus {
        connected: false,
        host: "127.0.0.1".to_string(),
        port: 4455,
        obs_version: None,
        websocket_version: None,
        message: "OBS has not been checked".to_string(),
    };
    let response = setup_response(
        connection,
        desired,
        cuecanvas_obs::BrowserSourceObservedState::missing(),
        vec![],
    );
    Ok(Json(status_payload(&response)))
}

async fn obs_connect(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<ObsConnectionRequest>,
) -> Result<Json<ObsConnectionStatus>, (StatusCode, Json<Value>)> {
    {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
    }

    let result = if request.mock {
        let mut transport = MockObsTransport::connected();
        connect_with_transport(&mut transport, &request).await
    } else {
        connect_real(&request).await
    };

    match result {
        Ok(status) => {
            let mut state = state.lock().await;
            update_obs_health(
                &mut state.project,
                HealthLevel::Healthy,
                vec![status.message.clone()],
            );
            Ok(Json(status))
        }
        Err(error) => {
            let mut state = state.lock().await;
            update_obs_health(
                &mut state.project,
                HealthLevel::Error,
                vec![error.to_string()],
            );
            Err(api_error(
                StatusCode::BAD_GATEWAY,
                format!("OBS connection failed: {error}"),
            ))
        }
    }
}

async fn obs_apply(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(mut request): Json<ObsSetupRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (overlay_connected, last_response) = {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
        request.desired = desired_obs_state_with_overrides(
            &state.project,
            &state.tokens,
            &headers,
            request.desired,
        );
        (
            overlay_connected(&state.project),
            state.obs_last_response.clone(),
        )
    };

    let result = if request.connection.mock {
        let mut transport = mock_transport_from_last(last_response);
        apply_with_transport(&mut transport, &request, overlay_connected).await
    } else {
        apply_real(&request, overlay_connected).await
    };
    obs_response_result(state, result).await
}

async fn obs_verify(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(mut request): Json<ObsSetupRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (overlay_connected, last_response) = {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
        request.desired = desired_obs_state_with_overrides(
            &state.project,
            &state.tokens,
            &headers,
            request.desired,
        );
        (
            overlay_connected(&state.project),
            state.obs_last_response.clone(),
        )
    };

    let result = if request.connection.mock {
        let mut transport = mock_transport_from_last(last_response);
        verify_with_transport(&mut transport, &request, overlay_connected).await
    } else {
        verify_real(&request, overlay_connected).await
    };
    obs_response_result(state, result).await
}

async fn recovery_candidates(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    let Some(package_dir) = &state.package_dir else {
        return Ok(Json(json!({ "candidates": [] })));
    };
    let autosave = package_dir.join("autosave");
    let candidates = [
        autosave::SNAPSHOT,
        autosave::PREVIOUS,
        "latest.project.json",
        "latest.show-definition.json",
        "latest.run-session.json",
        "latest.program-snapshot.json",
        "retained.program-snapshot.json",
        "recovery-info.json",
    ]
    .into_iter()
    .filter_map(|name| {
        let path = autosave.join(name);
        path.exists().then(|| {
            json!({
                "kind": name.trim_end_matches(".json"),
                "path": path.to_string_lossy(),
            })
        })
    })
    .collect::<Vec<_>>();
    Ok(Json(
        json!({ "candidates": candidates, "offer": state.recovery.as_ref().map(recovery::Offer::summary) }),
    ))
}

async fn save_project(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<ProjectPersistenceRequest>,
) -> Result<Json<ProjectPersistenceResponse>, (StatusCode, Json<Value>)> {
    let package_dir = package_path(&request.package_dir)?;
    let project = {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
        state.project.clone()
    };

    save_project_package(&package_dir, &project).map_err(project_io_error)?;

    {
        let mut state = state.lock().await;
        state.package_dir = Some(package_dir.clone());
        autosave::package_changed(&mut state);
    }

    Ok(Json(ProjectPersistenceResponse {
        package_dir: package_dir.to_string_lossy().to_string(),
        project,
    }))
}

async fn open_project(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<ProjectPersistenceRequest>,
) -> Result<Json<ProjectPersistenceResponse>, (StatusCode, Json<Value>)> {
    let package_dir = package_path(&request.package_dir)?;
    {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
        commands::check_live_state_policy(&state, "project.open").map_err(command_error)?;
    }

    let loaded = load_project_package(&package_dir).map_err(project_io_error)?;
    let offer = recovery::Offer::read(&package_dir, &loaded);

    let project = {
        let mut state = state.lock().await;
        // Live may have started while the package was loading.
        commands::check_live_state_policy(&state, "project.open").map_err(command_error)?;
        state.command_results.clear();
        state.project = loaded;
        state.sync_selected_output();
        state.package_dir = Some(package_dir.clone());
        autosave::package_changed(&mut state);
        state.recovery = offer;
        state.project.clone()
    };

    Ok(Json(ProjectPersistenceResponse {
        package_dir: package_dir.to_string_lossy().to_string(),
        project,
    }))
}

async fn external_input_update(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(_request): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    if !state.security.external_input_enabled {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "External input API is disabled for MVP",
        ));
    }
    require_external_input(&headers, &auth, &state.tokens)?;
    Err(api_error(
        StatusCode::NOT_IMPLEMENTED,
        "External input API is not implemented in MVP",
    ))
}

async fn command(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(envelope): Json<RuntimeCommandEnvelope>,
) -> Result<Json<RuntimeCommandResponse>, (StatusCode, Json<Value>)> {
    dispatch_editor_command(state, auth, headers, envelope).await
}

async fn import_data(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<DataImportRequest>,
) -> Result<Json<DataImportReport>, (StatusCode, Json<Value>)> {
    let payload = serde_json::to_value(request).map_err(|source| {
        api_error(
            StatusCode::BAD_REQUEST,
            format!("Cannot encode import request: {source}"),
        )
    })?;
    let response = dispatch_editor_command(
        state,
        auth,
        headers,
        CommandEnvelope {
            command: "data.import".to_string(),
            actor: Actor::local_user(),
            expected_revision: None,
            idempotency_key: None,
            payload,
        },
    )
    .await?;
    serde_json::from_value(response.0.result)
        .map(Json)
        .map_err(|source| api_error(StatusCode::INTERNAL_SERVER_ERROR, source.to_string()))
}

async fn dispatch_editor_command(
    shared: SharedRuntimeState,
    auth: AuthQuery,
    headers: HeaderMap,
    envelope: RuntimeCommandEnvelope,
) -> Result<Json<RuntimeCommandResponse>, (StatusCode, Json<Value>)> {
    let mut state = shared.lock().await;
    require_editor(&headers, &auth, &state.tokens)?;
    let outcome = commands::dispatch_command(&mut state, envelope).map_err(command_error)?;
    for event in outcome.events {
        if let RuntimeEvent::AutosaveChanged { revision, .. } = &event {
            autosave::schedule(&shared, &mut state, *revision);
        }
        let _ = state.event_tx.send(event);
    }
    Ok(Json(outcome.response))
}

async fn emergency_dispatch(
    state: SharedRuntimeState,
    auth: AuthQuery,
    headers: HeaderMap,
    command: &str,
    request: EmergencyRequest,
) -> Result<Json<ProgramSnapshot>, (StatusCode, Json<Value>)> {
    let response = dispatch_editor_command(
        state,
        auth,
        headers,
        CommandEnvelope {
            command: command.to_string(),
            actor: Actor::local_user(),
            expected_revision: None,
            idempotency_key: request.idempotency_key,
            payload: json!(EmergencyLivePayload {
                run_session_id: None,
                output_target_id: request.output_target_id,
            }),
        },
    )
    .await?;
    serde_json::from_value(response.0.result)
        .map(Json)
        .map_err(|source| api_error(StatusCode::INTERNAL_SERVER_ERROR, source.to_string()))
}

async fn preview_cue(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    AxumPath(cue_id): AxumPath<String>,
) -> Result<Json<PreviewSnapshot>, (StatusCode, Json<Value>)> {
    let response = dispatch_editor_command(
        state,
        auth,
        headers,
        CommandEnvelope {
            command: "live.previewCue".to_string(),
            actor: Actor::local_user(),
            expected_revision: None,
            idempotency_key: None,
            payload: json!(PreviewCuePayload {
                run_session_id: None,
                cue_id,
            }),
        },
    )
    .await?;
    serde_json::from_value(response.0.result)
        .map(Json)
        .map_err(|source| api_error(StatusCode::INTERNAL_SERVER_ERROR, source.to_string()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TakeRequest {
    output_target_id: String,
    preview_snapshot_id: String,
    preview_revision: u64,
    expected_program_revision: u64,
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EmergencyRequest {
    output_target_id: String,
    idempotency_key: Option<String>,
}

async fn take(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<TakeRequest>,
) -> Result<Json<ProgramSnapshot>, (StatusCode, Json<Value>)> {
    let response = dispatch_editor_command(
        state,
        auth,
        headers,
        CommandEnvelope {
            command: "live.take".to_string(),
            actor: Actor::local_user(),
            expected_revision: None,
            idempotency_key: request.idempotency_key,
            payload: json!(TakePayload {
                run_session_id: None,
                output_target_id: request.output_target_id,
                preview_snapshot_id: request.preview_snapshot_id,
                preview_revision: request.preview_revision,
                expected_program_revision: request.expected_program_revision,
            }),
        },
    )
    .await?;
    serde_json::from_value(response.0.result)
        .map(Json)
        .map_err(|source| api_error(StatusCode::INTERNAL_SERVER_ERROR, source.to_string()))
}

async fn clear(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<EmergencyRequest>,
) -> Result<Json<ProgramSnapshot>, (StatusCode, Json<Value>)> {
    emergency_dispatch(state, auth, headers, "live.clear", request).await
}

async fn blackout(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<EmergencyRequest>,
) -> Result<Json<ProgramSnapshot>, (StatusCode, Json<Value>)> {
    emergency_dispatch(state, auth, headers, "live.blackout", request).await
}

async fn restore(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    Json(request): Json<EmergencyRequest>,
) -> Result<Json<ProgramSnapshot>, (StatusCode, Json<Value>)> {
    emergency_dispatch(state, auth, headers, "live.restore", request).await
}

async fn program_snapshot(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Json<Option<ProgramSnapshot>>, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_overlay(&headers, &auth, &state.tokens)?;
    let run = state
        .project
        .run_sessions
        .first()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "No active RunSession"))?;
    Ok(Json(run.program_snapshot.clone()))
}

async fn asset_file(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    AxumPath(asset_id): AxumPath<String>,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    {
        let state = state.lock().await;
        require_overlay(&headers, &auth, &state.tokens)?;
    }
    serve_project_asset(state, &asset_id, &[AssetKind::Image, AssetKind::Video]).await
}

async fn font_file(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    AxumPath(font_id): AxumPath<String>,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    {
        let state = state.lock().await;
        require_overlay(&headers, &auth, &state.tokens)?;
    }
    serve_project_asset(state, &font_id, &[AssetKind::Font]).await
}

async fn overlay_program_html(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let state = state.lock().await;
    require_overlay(&headers, &auth, &state.tokens)?;
    let token = auth
        .overlay_token
        .as_deref()
        .or(auth.token.as_deref())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Overlay HTML requires a token query",
            )
        })?;
    let token_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());

    let html = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>CueCanvas Program Overlay</title>
    <style>
      html, body, #overlay { margin: 0; width: 100%; height: 100%; background: transparent; overflow: hidden; }
      body { font-family: Inter, system-ui, sans-serif; }
      .item { position: absolute; box-sizing: border-box; }
      .text { text-shadow: 0 6px 20px rgba(0, 0, 0, .45); }
      .image { object-fit: cover; border-radius: 10px; background: rgba(15, 23, 42, .65); }
      .blackout { position: fixed; inset: 0; background: #000; }
    </style>
  </head>
  <body>
    <div id="overlay"></div>
    <script>
      const token = __CUECANVAS_OVERLAY_TOKEN__;
      const query = token ? `?token=${encodeURIComponent(token)}` : '';
      let ws = null;
      function ackRendered(state) {
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ event: 'overlay.rendered', programRevision: state.programRevision }));
        }
      }
      function render(state) {
        const root = document.getElementById('overlay');
        root.innerHTML = '';
        for (const item of state.items || []) {
          if (item.kind === 'blackout') {
            root.innerHTML = '<div class="blackout"></div>';
            ackRendered(state);
            return;
          }
          if (item.kind === 'clear') continue;
          const frame = item.frame;
          const el = document.createElement(item.kind === 'image' ? 'img' : 'div');
          el.className = 'item ' + item.kind;
          el.style.left = frame.x + 'px';
          el.style.top = frame.y + 'px';
          el.style.width = frame.width + 'px';
          el.style.height = frame.height + 'px';
          el.style.zIndex = item.zIndex;
          if (item.kind === 'text') {
            el.textContent = item.text;
            el.style.fontSize = item.style.fontSize + 'px';
            el.style.color = item.style.color;
            el.style.fontWeight = item.style.weight === 'bold' ? '800' : '650';
          } else if (item.kind === 'image') {
            el.src = '/assets/' + encodeURIComponent(item.assetId) + query;
            el.alt = '';
            el.style.objectFit = item.fit;
          } else if (item.kind === 'rect') {
            el.style.background = item.style.fill;
            el.style.opacity = Math.max(0, Math.min(100, item.style.opacity)) / 100;
          }
          root.appendChild(el);
        }
        ackRendered(state);
      }
      function connect() {
        const protocol = location.protocol === 'https:' ? 'wss' : 'ws';
        ws = new WebSocket(`${protocol}://${location.host}/ws/overlay/program${query}`);
        ws.onmessage = event => {
          const snapshot = JSON.parse(event.data);
          render(snapshot?.overlayState ?? { items: [] });
        };
        ws.onclose = () => setTimeout(connect, 1000);
      }
      connect();
    </script>
  </body>
</html>"#
    .replace("__CUECANVAS_OVERLAY_TOKEN__", &token_json);

    Ok(Html(html).into_response())
}

async fn editor_index() -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    serve_web_asset("editor", "").await
}

async fn editor_asset(
    AxumPath(path): AxumPath<String>,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    serve_web_asset("editor", &path).await
}

async fn editor_ws(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    let mut rx = {
        let state = state.lock().await;
        require_editor(&headers, &auth, &state.tokens)?;
        state.event_tx.subscribe()
    };

    Ok(ws.on_upgrade(move |mut socket| async move {
        loop {
            tokio::select! {
                message = socket.next() => {
                    match message {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
                event = rx.recv() => {
                    match event {
                        Ok(event) => {
                            let Ok(text) = serde_json::to_string(&event) else {
                                continue;
                            };
                            if socket.send(Message::Text(text)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }))
}

async fn overlay_program_ws(
    State(state): State<SharedRuntimeState>,
    Query(auth): Query<AuthQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    {
        let state = state.lock().await;
        require_overlay(&headers, &auth, &state.tokens)?;
    }

    Ok(ws.on_upgrade(move |mut socket| async move {
        // Subscribe and read the snapshot under one lock so updates cannot
        // fall between the two or replay an older frame after the snapshot.
        let (mut rx, snapshot) = {
            let mut state = state.lock().await;
            state.overlay_joined();
            let snapshot = state.project.run_sessions.first()
                .and_then(|run| run.program_snapshot.clone());
            (state.event_tx.subscribe(), snapshot)
        };
        let mut sent_id = snapshot.as_ref().map(|program| program.id.clone());
        if let Ok(text) = serde_json::to_string(&snapshot) {
            let _ = socket.send(Message::Text(text)).await;
        }

        loop {
            tokio::select! {
                message = socket.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(message) = serde_json::from_str::<OverlayClientMessage>(&text) {
                                if message.event.as_deref() == Some("overlay.rendered") {
                                    let mut state = state.lock().await;
                                    if !current_render(&state.project, sent_id.as_deref(), message.program_revision) {
                                        continue;
                                    }
                                    mark_overlay_rendered(&mut state.project, message.program_revision);
                                    let revision = state
                                        .project
                                        .run_sessions
                                        .first()
                                        .map(|run| run.revisions.runtime_revision)
                                        .unwrap_or_default();
                                    let _ = state.event_tx.send(RuntimeEvent::OverlayRendered {
                                        source: Actor::System,
                                        revision,
                                        payload: json!({ "programRevision": message.program_revision }),
                                    });
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
                event = rx.recv() => {
                    match event {
                        Ok(RuntimeEvent::ProgramChanged { payload, .. }) => {
                            let Ok(text) = serde_json::to_string(&payload) else {
                                continue;
                            };
                            if socket.send(Message::Text(text)).await.is_err() {
                                break;
                            }
                            sent_id = Some(payload.id.clone());
                        }
                        Ok(RuntimeEvent::AutosaveChanged { ref payload, .. }) if payload["restored"] != true => {}
                        Ok(RuntimeEvent::AutosaveChanged { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot = {
                                let state = state.lock().await;
                                rx = state.event_tx.subscribe();
                                state.project.run_sessions.first()
                                    .and_then(|run| run.program_snapshot.clone())
                            };
                            let Ok(text) = serde_json::to_string(&snapshot) else {
                                break;
                            };
                            if socket.send(Message::Text(text)).await.is_err() {
                                break;
                            }
                            sent_id = snapshot.map(|program| program.id);
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }

        state.lock().await.overlay_left();
    }))
}

impl RuntimeState {
    fn overlay_joined(&mut self) {
        self.overlay_clients += 1;
        if self.overlay_clients == 1 {
            mark_overlay_connected(&mut self.project);
            self.send_overlay_connection("connected");
        }
    }

    fn overlay_left(&mut self) {
        self.overlay_clients -= 1;
        if self.overlay_clients == 0 {
            mark_overlay_disconnected(&mut self.project);
            self.send_overlay_connection("disconnected");
        }
    }

    fn send_overlay_connection(&self, connection: &str) {
        let revision = self
            .project
            .run_sessions
            .first()
            .map(|run| run.revisions.runtime_revision)
            .unwrap_or_default();
        let _ = self.event_tx.send(RuntimeEvent::OverlayConnectionChanged {
            source: Actor::System,
            revision,
            payload: json!({ "state": connection }),
        });
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverlayClientMessage {
    event: Option<String>,
    program_revision: Option<u64>,
}

fn mark_overlay_connected(project: &mut ProjectPackage) {
    if let Some(run) = project.run_sessions.first_mut() {
        run.output_connection_state = ConnectionState::Connected;
        run.overlay_health = HealthStatus {
            status: HealthLevel::Healthy,
            messages: vec!["Program Overlay WebSocket connected".to_string()],
        };
        run.revisions.runtime_revision += 1;
    }
}

fn current_render(project: &ProjectPackage, sent_id: Option<&str>, revision: Option<u64>) -> bool {
    project
        .run_sessions
        .first()
        .and_then(|run| run.program_snapshot.as_ref())
        .is_some_and(|program| {
            sent_id == Some(program.id.as_str()) && revision == Some(program.program_revision)
        })
}

fn mark_overlay_rendered(project: &mut ProjectPackage, program_revision: Option<u64>) {
    if let Some(run) = project.run_sessions.first_mut() {
        run.output_connection_state = ConnectionState::Connected;
        run.overlay_health = HealthStatus {
            status: HealthLevel::Healthy,
            messages: vec![match program_revision {
                Some(revision) => format!("Program Overlay rendered ProgramRevision {revision}"),
                None => "Program Overlay rendered latest snapshot".to_string(),
            }],
        };
        run.revisions.runtime_revision += 1;
    }
}

fn mark_overlay_disconnected(project: &mut ProjectPackage) {
    if let Some(run) = project.run_sessions.first_mut() {
        run.output_connection_state = ConnectionState::Disconnected;
        run.overlay_health = HealthStatus {
            status: HealthLevel::Warning,
            messages: vec!["Program Overlay WebSocket disconnected".to_string()],
        };
        run.revisions.runtime_revision += 1;
    }
}

async fn obs_response_result(
    state: SharedRuntimeState,
    result: Result<ObsSetupResponse, cuecanvas_obs::ObsError>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match result {
        Ok(response) => {
            let payload = status_payload(&response);
            let (level, messages) = health_messages(&response.issues);
            let mut state = state.lock().await;
            update_obs_health(&mut state.project, level, messages);
            state.obs_last_response = Some(response);
            if let Ok(preflight) = commands::preflight_state_for_project(&state.project) {
                let revision = state
                    .project
                    .run_sessions
                    .first()
                    .map(|run| run.revisions.runtime_revision)
                    .unwrap_or_default();
                let _ = state.event_tx.send(RuntimeEvent::PreflightChanged {
                    source: Actor::System,
                    revision,
                    payload: json!(preflight),
                });
            }
            Ok(Json(payload))
        }
        Err(error) => {
            let mut state = state.lock().await;
            update_obs_health(
                &mut state.project,
                HealthLevel::Error,
                vec![error.to_string()],
            );
            Err(api_error(
                StatusCode::BAD_GATEWAY,
                format!("OBS setup failed: {error}"),
            ))
        }
    }
}

fn update_obs_health(project: &mut ProjectPackage, status: HealthLevel, messages: Vec<String>) {
    if let Some(run) = project.run_sessions.first_mut() {
        run.obs_health = HealthStatus { status, messages };
        run.revisions.runtime_revision += 1;
    }
}

fn mock_transport_from_last(last_response: Option<ObsSetupResponse>) -> MockObsTransport {
    let mut transport = MockObsTransport::connected();
    if let Some(response) = last_response {
        transport.observed.insert(
            (
                response.desired.scene_name.clone(),
                response.desired.source_name.clone(),
            ),
            response.observed,
        );
    }
    transport
}

fn overlay_connected(project: &ProjectPackage) -> bool {
    project
        .run_sessions
        .first()
        .is_some_and(|run| run.output_connection_state == ConnectionState::Connected)
}

fn desired_obs_state(
    project: &ProjectPackage,
    tokens: &RuntimeTokens,
    headers: &HeaderMap,
) -> BrowserSourceDesiredState {
    desired_obs_state_with_overrides(
        project,
        tokens,
        headers,
        BrowserSourceDesiredState::new(
            String::new(),
            Stage {
                width: 0,
                height: 0,
            },
        ),
    )
}

fn desired_obs_state_with_overrides(
    project: &ProjectPackage,
    tokens: &RuntimeTokens,
    headers: &HeaderMap,
    overrides: BrowserSourceDesiredState,
) -> BrowserSourceDesiredState {
    let stage = project
        .show_definitions
        .first()
        .and_then(|show| {
            show.output_targets
                .first()
                .map(|target| target.stage.clone())
        })
        .or_else(|| {
            project
                .show_definitions
                .first()
                .map(|show| show.stage.clone())
        })
        .unwrap_or(Stage {
            width: 1920,
            height: 1080,
        });
    let mut desired = BrowserSourceDesiredState::new(overlay_program_url(headers, tokens), stage);
    if !overrides.scene_name.trim().is_empty() {
        desired.scene_name = overrides.scene_name;
    }
    if !overrides.source_name.trim().is_empty() {
        desired.source_name = overrides.source_name;
    }
    if !overrides.custom_css.trim().is_empty() {
        desired.custom_css = overrides.custom_css;
    }
    desired.shutdown_when_not_visible = overrides.shutdown_when_not_visible;
    desired.refresh_when_active = overrides.refresh_when_active;
    desired
}

fn overlay_program_url(headers: &HeaderMap, tokens: &RuntimeTokens) -> String {
    let host = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .filter(|host| valid_local_host_header(host))
        .unwrap_or("127.0.0.1:4317");
    format!(
        "http://{host}/overlay/program?token={}",
        tokens.overlay_token
    )
}

fn valid_local_host_header(host: &str) -> bool {
    let host_without_port = host
        .strip_prefix('[')
        .and_then(|value| value.split(']').next())
        .unwrap_or_else(|| host.split(':').next().unwrap_or(host));
    matches!(host_without_port, "127.0.0.1" | "localhost" | "::1")
}

fn valid_request_host(headers: &HeaderMap) -> bool {
    headers
        .get("host")
        .map(|value| value.to_str().ok().is_some_and(valid_local_host_header))
        .unwrap_or(true)
}

fn valid_request_origin(headers: &HeaderMap) -> bool {
    headers
        .get("origin")
        .map(|value| value.to_str().ok().is_some_and(valid_local_origin))
        .unwrap_or(true)
}

fn valid_local_origin(origin: &str) -> bool {
    let Ok(uri) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return false;
    }
    uri.host().is_some_and(valid_local_host_header)
}

fn payload_exceeds_limit(headers: &HeaderMap, max_payload_bytes: usize) -> bool {
    headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > max_payload_bytes)
}

fn apply_rate_limit(
    state: &mut RuntimeState,
    headers: &HeaderMap,
    rate_limit_per_minute: u32,
) -> Result<(), (StatusCode, Json<Value>)> {
    if rate_limit_per_minute == 0 {
        return Ok(());
    }
    let key = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .filter(|host| valid_local_host_header(host))
        .unwrap_or("localhost")
        .to_string();
    let minute = current_minute();
    let bucket = state
        .rate_limits
        .entry(key)
        .or_insert(RateLimitBucket { minute, count: 0 });
    if bucket.minute != minute {
        bucket.minute = minute;
        bucket.count = 0;
    }
    bucket.count = bucket.count.saturating_add(1);
    if bucket.count > rate_limit_per_minute {
        Err(api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Local request rate limit exceeded",
        ))
    } else {
        Ok(())
    }
}

fn current_minute() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() / 60)
        .unwrap_or_default()
}

async fn serve_project_asset(
    state: SharedRuntimeState,
    asset_id: &str,
    allowed_kinds: &[AssetKind],
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    let (package_dir, asset_path) = {
        let state = state.lock().await;
        let package_dir = state.package_dir.clone().ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "Project package directory is not set; asset URLs require an opened or saved .cuecanvas package",
            )
        })?;
        let asset = state
            .project
            .show_definitions
            .iter()
            .flat_map(|show| show.assets.iter())
            .find(|asset| asset.id == asset_id && allowed_kinds.contains(&asset.kind))
            .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Asset not found"))?;
        (package_dir, asset.path.clone())
    };

    let root = package_dir.canonicalize().map_err(|source| {
        api_error(
            StatusCode::BAD_REQUEST,
            format!("Cannot canonicalize package directory: {source}"),
        )
    })?;
    let path = root.join(&asset_path).canonicalize().map_err(|source| {
        api_error(
            StatusCode::NOT_FOUND,
            format!("Cannot read asset path {asset_path}: {source}"),
        )
    })?;
    if !path.starts_with(&root) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Asset path escapes the .cuecanvas package",
        ));
    }

    let bytes = std::fs::read(&path).map_err(|source| {
        api_error(
            StatusCode::NOT_FOUND,
            format!("Cannot read asset file {}: {source}", path.display()),
        )
    })?;
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type_for_path(&path))
        .body(axum::body::Body::from(bytes))
        .map_err(|source| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot build asset response: {source}"),
            )
        })
}

async fn serve_web_asset(
    app_name: &str,
    request_path: &str,
) -> Result<Response<axum::body::Body>, (StatusCode, Json<Value>)> {
    let root = web_dist_dir(app_name).ok_or_else(|| {
        api_error(
            StatusCode::NOT_FOUND,
            format!("Built {app_name} assets were not found"),
        )
    })?;
    let relative = safe_relative_path(request_path)?;
    let mut path = if relative.as_os_str().is_empty() {
        root.join("index.html")
    } else {
        root.join(&relative)
    };
    if !path.exists()
        && request_path
            .split('/')
            .last()
            .is_some_and(|name| !name.contains('.'))
    {
        path = root.join("index.html");
    }
    let canonical_root = root.canonicalize().map_err(|source| {
        api_error(
            StatusCode::BAD_REQUEST,
            format!("Cannot canonicalize web asset directory: {source}"),
        )
    })?;
    let canonical_path = path.canonicalize().map_err(|source| {
        api_error(
            StatusCode::NOT_FOUND,
            format!("Cannot read web asset: {source}"),
        )
    })?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Web asset path escapes the bundled asset directory",
        ));
    }
    let bytes = std::fs::read(&canonical_path).map_err(|source| {
        api_error(
            StatusCode::NOT_FOUND,
            format!(
                "Cannot read web asset {}: {source}",
                canonical_path.display()
            ),
        )
    })?;
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type_for_path(&canonical_path))
        .body(axum::body::Body::from(bytes))
        .map_err(|source| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot build web asset response: {source}"),
            )
        })
}

fn web_dist_dir(app_name: &str) -> Option<PathBuf> {
    let env_name = format!("CUECANVAS_{}_DIST", app_name.to_ascii_uppercase());
    if let Some(path) = std::env::var_os(env_name).map(PathBuf::from) {
        if path.join("index.html").exists() {
            return Some(path);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(contents_dir) = exe.parent().and_then(|path| path.parent()) {
            let bundled = contents_dir.join("Resources").join(app_name);
            if bundled.join("index.html").exists() {
                return Some(bundled);
            }
        }
    }

    let dev_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)?;
    let dev_dist = dev_root.join("apps").join(app_name).join("dist");
    dev_dist.join("index.html").exists().then_some(dev_dist)
}

fn safe_relative_path(value: &str) -> Result<PathBuf, (StatusCode, Json<Value>)> {
    let mut path = PathBuf::new();
    for component in Path::new(value).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            _ => {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "Path traversal is not allowed",
                ));
            }
        }
    }
    Ok(path)
}

fn content_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("map") => "application/json",
        Some("otf") => "font/otf",
        Some("ttf") => "font/ttf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn package_path(value: &str) -> Result<PathBuf, (StatusCode, Json<Value>)> {
    let raw_path = PathBuf::from(value.trim());
    let path = safe_relative_or_absolute_path(&raw_path)?;
    if path.as_os_str().is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "packageDir is required"));
    }
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".cuecanvas"))
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "packageDir must point to a .cuecanvas package directory",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let canonical_parent = parent.canonicalize().map_err(|source| {
        api_error(
            StatusCode::BAD_REQUEST,
            format!("Cannot canonicalize package parent: {source}"),
        )
    })?;
    Ok(canonical_parent.join(path.file_name().unwrap_or_default()))
}

fn safe_relative_or_absolute_path(path: &Path) -> Result<PathBuf, (StatusCode, Json<Value>)> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                clean.push(component.as_os_str())
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "Path traversal is not allowed in packageDir",
                ));
            }
        }
    }
    Ok(clean)
}

fn require_editor(
    headers: &HeaderMap,
    auth: &AuthQuery,
    tokens: &RuntimeTokens,
) -> Result<(), (StatusCode, Json<Value>)> {
    if bearer_matches(headers, &tokens.editor_token)
        || header_matches(headers, "x-cuecanvas-editor-token", &tokens.editor_token)
        || auth
            .editor_token
            .as_deref()
            .is_some_and(|token| secure_eq(token, &tokens.editor_token))
        || auth
            .token
            .as_deref()
            .is_some_and(|token| secure_eq(token, &tokens.editor_token))
    {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            "Missing or invalid editor token",
        ))
    }
}

fn require_overlay(
    headers: &HeaderMap,
    auth: &AuthQuery,
    tokens: &RuntimeTokens,
) -> Result<(), (StatusCode, Json<Value>)> {
    if bearer_matches(headers, &tokens.overlay_token)
        || header_matches(headers, "x-cuecanvas-overlay-token", &tokens.overlay_token)
        || auth
            .overlay_token
            .as_deref()
            .is_some_and(|token| secure_eq(token, &tokens.overlay_token))
        || auth
            .token
            .as_deref()
            .is_some_and(|token| secure_eq(token, &tokens.overlay_token))
    {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            "Missing or invalid overlay token",
        ))
    }
}

fn require_external_input(
    headers: &HeaderMap,
    auth: &AuthQuery,
    tokens: &RuntimeTokens,
) -> Result<(), (StatusCode, Json<Value>)> {
    let Some(expected) = tokens.external_input_token.as_deref() else {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "External input token is not configured",
        ));
    };
    if bearer_matches(headers, expected)
        || header_matches(headers, "x-cuecanvas-external-input-token", expected)
        || auth
            .external_input_token
            .as_deref()
            .is_some_and(|token| secure_eq(token, expected))
        || auth
            .token
            .as_deref()
            .is_some_and(|token| secure_eq(token, expected))
    {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            "Missing or invalid external input token",
        ))
    }
}

fn bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| secure_eq(token, expected))
}

fn header_matches(headers: &HeaderMap, header_name: &str, expected: &str) -> bool {
    headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|token| secure_eq(token, expected))
}

fn secure_eq(candidate: &str, expected: &str) -> bool {
    if candidate.len() != expected.len() {
        return false;
    }
    candidate
        .bytes()
        .zip(expected.bytes())
        .fold(0_u8, |acc, (left, right)| acc | (left ^ right))
        == 0
}

fn project_io_error(error: ProjectIoError) -> (StatusCode, Json<Value>) {
    let status = match &error {
        ProjectIoError::Io { path, source }
            if source.kind() == std::io::ErrorKind::NotFound
                && path.ends_with(Path::new("project.json")) =>
        {
            StatusCode::NOT_FOUND
        }
        _ => StatusCode::BAD_REQUEST,
    };
    api_error(status, error.to_string())
}

fn command_error(error: commands::CommandError) -> (StatusCode, Json<Value>) {
    api_error(error.status, error.message)
}

fn api_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({ "error": redact_sensitive(message.into()) })),
    )
}

fn redact_sensitive(mut message: String) -> String {
    for prefix in ["editor-", "overlay-", "external-input-"] {
        let mut search_from = 0;
        while let Some(offset) = message[search_from..].find(prefix) {
            let start = search_from + offset;
            let end = message[start..]
                .find(|character: char| {
                    !(character.is_ascii_alphanumeric()
                        || character == '-'
                        || character == '_'
                        || character == '.')
                })
                .map(|end| start + end)
                .unwrap_or_else(|| message.len());
            message.replace_range(start..end, &format!("{prefix}<redacted>"));
            search_from = start + prefix.len() + "<redacted>".len();
        }
    }

    for marker in [
        "token=",
        "editorToken=",
        "overlayToken=",
        "externalInputToken=",
    ] {
        let mut search_from = 0;
        while let Some(offset) = message[search_from..].find(marker) {
            let start = search_from + offset + marker.len();
            let end = message[start..]
                .find(|character: char| matches!(character, '&' | '"' | '\'' | ' ' | '\n'))
                .map(|end| start + end)
                .unwrap_or_else(|| message.len());
            message.replace_range(start..end, "<redacted>");
            search_from = start + "<redacted>".len();
        }
    }

    message
}

fn now_string() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    format!("unix:{seconds}")
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use cuecanvas_model::{
        Asset, AssetKind, HealthLevel, HealthStatus, Origin, OverlayItem, PreviewSnapshot,
        ProgramSnapshot, ProjectPackage,
    };
    use serde::de::DeserializeOwned;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn runtime_preview_and_take_routes_commit_snapshot() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(connected_state_with_tokens(tokens.clone()));

        let preview_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/preview/cue-001")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_response.status(), StatusCode::OK);
        let preview: PreviewSnapshot = response_json(preview_response).await;

        let take_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/take")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "outputTargetId": "output-program-obs",
                            "previewSnapshotId": preview.id,
                            "previewRevision": preview.preview_revision,
                            "expectedProgramRevision": 0,
                            "idempotencyKey": "route-test-take"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(take_response.status(), StatusCode::OK);
        let program: ProgramSnapshot = response_json(take_response).await;

        assert_eq!(program.source_preview_snapshot_id, preview.id);
        assert_eq!(program.program_revision, 1);
        assert_eq!(
            program.resolved_data["instance-main-lower-third.primaryText"],
            json!("Cat")
        );
    }

    #[tokio::test]
    async fn runtime_rejects_missing_or_wrong_capability_tokens() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(state_with_tokens(tokens.clone()));

        let no_token_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/project")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_token_response.status(), StatusCode::UNAUTHORIZED);

        let overlay_mutation_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/preview/cue-001")
                    .header("x-cuecanvas-overlay-token", &tokens.overlay_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(overlay_mutation_response.status(), StatusCode::UNAUTHORIZED);

        let overlay_read_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/overlay/program/snapshot")
                    .header("x-cuecanvas-overlay-token", &tokens.overlay_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(overlay_read_response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn runtime_separates_editor_overlay_and_external_input_tokens() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(state_with_tokens(tokens.clone()));

        let editor_snapshot_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/overlay/program/snapshot?token=test-editor-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(editor_snapshot_response.status(), StatusCode::UNAUTHORIZED);

        let editor_overlay_html_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/overlay/program?token=test-editor-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            editor_overlay_html_response.status(),
            StatusCode::UNAUTHORIZED
        );

        let missing_overlay_html_query_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/overlay/program")
                    .header("x-cuecanvas-overlay-token", &tokens.overlay_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            missing_overlay_html_query_response.status(),
            StatusCode::BAD_REQUEST
        );

        let editor_asset_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-cat-photo?token=test-editor-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(editor_asset_response.status(), StatusCode::UNAUTHORIZED);

        let editor_font_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/fonts/font-inter?token=test-editor-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(editor_font_response.status(), StatusCode::UNAUTHORIZED);

        let editor_overlay_ws_response = app
            .clone()
            .oneshot(overlay_ws_request(
                "/ws/overlay/program?token=test-editor-token",
            ))
            .await
            .unwrap();
        assert_eq!(
            editor_overlay_ws_response.status(),
            StatusCode::UPGRADE_REQUIRED
        );
        let overlay_ws_auth = require_overlay(
            &HeaderMap::new(),
            &AuthQuery {
                token: Some(tokens.editor_token.clone()),
                ..AuthQuery::default()
            },
            &tokens,
        );
        assert_eq!(overlay_ws_auth.unwrap_err().0, StatusCode::UNAUTHORIZED);

        let external_input_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/external-input/update?token=test-external-input-token")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(external_input_response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn runtime_security_middleware_rejects_bad_host_origin_payload_and_rate() {
        let tokens = RuntimeTokens::for_tests();
        let state = state_with_tokens(tokens.clone());
        {
            let mut state = state.lock().await;
            state.security.max_payload_bytes = 8;
            state.security.rate_limit_per_minute = 2;
        }
        let app = app(state);

        let bad_host_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .header("host", "evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host_response.status(), StatusCode::FORBIDDEN);

        let bad_origin_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/project")
                    .header("origin", "https://evil.example")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_origin_response.status(), StatusCode::FORBIDDEN);

        let oversized_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .header("content-length", "64")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(oversized_response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/health")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        let rate_limited_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rate_limited_response.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn asset_route_rejects_traversal_and_safe_errors_redact_tokens() {
        let tokens = RuntimeTokens {
            editor_token: "editor-secret-token".to_string(),
            overlay_token: "overlay-secret-token".to_string(),
            external_input_token: Some("external-input-secret-token".to_string()),
        };
        let state = connected_state_with_tokens(tokens.clone());
        let package_dir = temp_package_dir("asset-traversal");
        let outside_path = package_dir.parent().unwrap().join("outside.png");
        let image_dir = package_dir.join("assets/images");
        fs::create_dir_all(&image_dir).unwrap();
        fs::write(image_dir.join("ok.png"), b"ok").unwrap();
        fs::write(&outside_path, b"outside").unwrap();
        {
            let mut state = state.lock().await;
            state.package_dir = Some(package_dir.clone());
            state.project.show_definitions[0].assets[0].path = "../outside.png".to_string();
            state.project.show_definitions[0].assets.push(Asset {
                id: "asset-leaky".to_string(),
                kind: AssetKind::Image,
                path: "assets/images/overlay-secret-token.png".to_string(),
                origin: Origin::system(),
                extensions: BTreeMap::new(),
            });
        }
        let app = app(state);

        let traversal_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-cat-photo?token=overlay-secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(traversal_response.status(), StatusCode::FORBIDDEN);

        let leaky_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-leaky?token=overlay-secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(leaky_response.status(), StatusCode::NOT_FOUND);
        let body: Value = response_json(leaky_response).await;
        let message = body["error"].as_str().unwrap();
        assert!(!message.contains("overlay-secret-token"));
        assert!(message.contains("overlay-<redacted>"));

        let _ = fs::remove_dir_all(package_dir);
        let _ = fs::remove_file(outside_path);
    }

    #[tokio::test]
    async fn runtime_take_is_blocked_when_program_output_is_disconnected() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(state_with_tokens(tokens.clone()));

        let preview_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/preview/cue-001")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_response.status(), StatusCode::OK);
        let preview: PreviewSnapshot = response_json(preview_response).await;

        let take_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/take")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "outputTargetId": "output-program-obs",
                            "previewSnapshotId": preview.id,
                            "previewRevision": preview.preview_revision,
                            "expectedProgramRevision": 0,
                            "idempotencyKey": "route-test-take-disconnected"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(take_response.status(), StatusCode::CONFLICT);
        let body: Value = response_json(take_response).await;
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("output.disconnected")
        );
    }

    #[tokio::test]
    async fn runtime_take_broadcasts_program_changed_event() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let mut rx = {
            let state = state.lock().await;
            state.event_tx.subscribe()
        };
        let app = app(state);

        let committed = commit_demo_program(app, &tokens).await;
        let mut saw_program = false;
        for _ in 0..8 {
            let event = rx.recv().await.unwrap();
            if matches!(
                event,
                RuntimeEvent::ProgramChanged { payload, .. } if payload.id == committed.id
            ) {
                saw_program = true;
                break;
            }
        }
        assert!(saw_program);
    }

    #[tokio::test]
    async fn test_pattern_command_commits_rect_program_and_broadcasts_event() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let mut rx = {
            let state = state.lock().await;
            state.event_tx.subscribe()
        };
        let app = app(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "live.testPattern",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": null,
                            "idempotencyKey": "route-test-pattern",
                            "payload": { "outputTargetId": "output-program-obs" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: RuntimeCommandResponse = response_json(response).await;
        let program: ProgramSnapshot = serde_json::from_value(body.result).unwrap();
        assert_eq!(program.source_cue_id, "test-pattern");
        assert!(
            program
                .overlay_state
                .items
                .iter()
                .any(|item| matches!(item, OverlayItem::Rect(_)))
        );

        let mut saw_program = false;
        for _ in 0..8 {
            let event = rx.recv().await.unwrap();
            if matches!(
                event,
                RuntimeEvent::ProgramChanged { payload, .. } if payload.id == program.id
            ) {
                saw_program = true;
                break;
            }
        }
        assert!(saw_program);
    }

    #[tokio::test]
    async fn obs_routes_apply_mock_setup_with_runtime_overlay_url() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());

        let overlay_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/obs/apply")
                    .header("x-cuecanvas-overlay-token", &tokens.overlay_token)
                    .header("content-type", "application/json")
                    .body(Body::from(obs_setup_payload("ignored-secret").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(overlay_response.status(), StatusCode::UNAUTHORIZED);

        let apply_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/obs/apply")
                    .header("host", "127.0.0.1:4999")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(obs_setup_payload("super-secret").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_response.status(), StatusCode::OK);
        let applied: Value = response_json(apply_response).await;
        assert_eq!(
            applied["desired"]["url"],
            json!("http://127.0.0.1:4999/overlay/program?token=test-overlay-token")
        );
        assert_eq!(applied["observed"]["url"], applied["desired"]["url"]);
        assert_eq!(applied["issues"], json!([]));
        assert!(
            applied["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|action| action.as_str().unwrap().contains("Created Browser Source"))
        );

        let verify_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/obs/verify")
                    .header("host", "127.0.0.1:4999")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(obs_setup_payload("super-secret").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(verify_response.status(), StatusCode::OK);
        let verified: Value = response_json(verify_response).await;
        assert_eq!(verified["issues"], json!([]));

        let project_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/project")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let project_body = String::from_utf8(
            to_bytes(project_response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!project_body.contains("super-secret"));
        assert!(!project_body.contains("test-overlay-token"));

        let state = state.lock().await;
        assert_eq!(
            state.project.run_sessions[0].obs_health.status,
            HealthLevel::Healthy
        );
    }

    async fn post_command(app: Router, tokens: &RuntimeTokens, command: Value) -> Response<Body> {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/commands")
                .header("x-cuecanvas-editor-token", &tokens.editor_token)
                .header("content-type", "application/json")
                .body(Body::from(command.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn editor_checks_actor_before_replaying_cached_results() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let mut edit = json!({
            "command":"show.updateStage", "actor": Actor::local_user(),
            "idempotencyKey":"stage", "payload":{"stage":{"width":1280,"height":720}}
        });
        assert_eq!(
            post_command(app.clone(), &tokens, edit.clone())
                .await
                .status(),
            StatusCode::OK
        );
        let before = state.lock().await.project.clone();
        for actor in [
            Actor::System,
            Actor::Recovery,
            Actor::User {
                user_id: "other".into(),
            },
        ] {
            edit["actor"] = json!(actor);
            assert_eq!(
                post_command(app.clone(), &tokens, edit.clone())
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(state.lock().await.project, before);
    }

    #[tokio::test]
    async fn program_retries_do_not_mutate_or_rebroadcast() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let mut command =
            json!({"actor":Actor::local_user(),"payload":{"outputTargetId":"output-program-obs"}});
        for action in ["live.take", "live.blackout", "live.restore", "live.clear"] {
            command["command"] = json!(action);
            for key in [Value::Null, json!("  ")] {
                command["idempotencyKey"] = key;
                assert_eq!(
                    post_command(app.clone(), &tokens, command.clone())
                        .await
                        .status(),
                    StatusCode::BAD_REQUEST
                );
            }
        }
        command["idempotencyKey"] = json!("clear-once");
        let first = post_command(app.clone(), &tokens, command.clone()).await;
        assert_eq!(first.status(), StatusCode::OK);
        let before = state.lock().await.project.clone();
        let mut events = state.lock().await.event_tx.subscribe();
        let retry = post_command(app.clone(), &tokens, command.clone()).await;
        assert_eq!(
            response_json::<Value>(first).await,
            response_json::<Value>(retry).await
        );
        command["command"] = json!("live.blackout");
        assert_eq!(
            post_command(app, &tokens, command).await.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(state.lock().await.project, before);
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn editor_entity_payloads_use_the_selected_show_and_its_revision() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let program = commit_demo_program(app.clone(), &tokens).await;
        let active = state.lock().await.project.show_definitions[0].clone();
        let mut second = active.clone();
        second.id = "second-show".into();
        second.revision += 10;
        let mut revision = second.revision;
        state.lock().await.project.show_definitions.push(second);
        let payloads: Vec<Value> =
            serde_json::from_str(include_str!("../../../fixtures/entity-upsert.json")).unwrap();
        assert_eq!(payloads.len(), 3);
        for payload in payloads {
            let mut command = json!({
                "actor":Actor::local_user(), "command":"entity.upsert",
                "payload":payload, "expectedRevision":active.revision
            });
            let before = state.lock().await.project.clone();
            let stale = post_command(app.clone(), &tokens, command.clone()).await;
            assert_eq!(stale.status(), StatusCode::CONFLICT);
            assert_eq!(state.lock().await.project, before);
            command["expectedRevision"] = json!(revision);
            let saved = post_command(app.clone(), &tokens, command).await;
            assert_eq!(saved.status(), StatusCode::OK);
            revision += 1;
            let guard = state.lock().await;
            assert_eq!(guard.project.show_definitions[0], active);
            assert_eq!(guard.project.show_definitions[1].revision, revision);
            assert_eq!(
                guard.project.run_sessions[0].program_snapshot.as_ref(),
                Some(&program)
            );
        }
        let guard = state.lock().await;
        let entities = &guard.project.show_definitions[1].typed_entities;
        assert!(
            entities
                .people
                .iter()
                .any(|p| p.id == "fixture-id" && p.display_name == "Ada")
        );
        assert!(
            entities
                .sessions
                .iter()
                .any(|s| s.id == "fixture-id" && s.speaker_refs == ["p1", "p2"])
        );
        assert!(
            entities
                .sponsors
                .iter()
                .any(|s| s.id == "fixture-id" && s.tier.as_deref() == Some("Gold"))
        );
    }

    #[tokio::test]
    async fn unknown_show_never_falls_back_to_the_active_show() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let before = state.lock().await.project.clone();
        for field in ["showDefinitionId", "show_definition_id"] {
            let command = json!({
                "actor":Actor::local_user(), "command":"entity.upsert",
                "payload":{(field):"missing", "entityType":"people",
                    "entity":{"id":"p1", "displayName":"Ada", "origin":Origin::local_user()}}
            });
            let response = post_command(app.clone(), &tokens, command).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(state.lock().await.project, before);
    }

    #[tokio::test]
    async fn opening_a_run_selects_its_show_and_protects_inactive_output() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let committed = commit_demo_program(app.clone(), &tokens).await;
        let original = state.lock().await.project.run_sessions[0].clone();
        {
            let guard = state.lock().await;
            assert!(current_render(
                &guard.project,
                Some(&committed.id),
                Some(committed.program_revision)
            ));
            assert!(!current_render(
                &guard.project,
                Some("previous-snapshot"),
                Some(committed.program_revision)
            ));
            assert!(!current_render(
                &guard.project,
                Some(&committed.id),
                Some(0)
            ));
        }
        let create = json!({
            "command":"project.createShow", "idempotencyKey":"create-second", "actor":Actor::local_user(),
            "payload":{"name":"Second", "stage":{"width":1280,"height":720}}
        });
        assert_eq!(
            post_command(app.clone(), &tokens, create.clone())
                .await
                .status(),
            StatusCode::OK
        );
        let before = state.lock().await.project.clone();
        assert_ne!(before.run_sessions[0].id, original.id);
        assert!(overlay_connected(&before));
        assert!(!current_render(
            &before,
            Some(&committed.id),
            Some(committed.program_revision)
        ));
        assert_eq!(
            before.run_sessions[0].show_definition_id,
            before.show_definitions[0].id
        );
        assert_eq!(
            before.run_sessions[0].live_state,
            cuecanvas_model::LiveState::Setup
        );
        let clear = json!({
            "command":"live.clear","actor":Actor::local_user(),"idempotencyKey":"inactive-clear",
            "payload":{"runSessionId":original.id,"outputTargetId":"output-program-obs"}
        });
        assert_eq!(
            post_command(app.clone(), &tokens, clear).await.status(),
            StatusCode::CONFLICT
        );
        assert_eq!(state.lock().await.project, before);
        state.lock().await.overlay_left();
        let open = json!({"command":"run.open","actor":Actor::local_user(),"payload":{"runSessionId":original.id}});
        assert_eq!(
            post_command(app.clone(), &tokens, open).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            post_command(app, &tokens, create).await.status(),
            StatusCode::OK
        );
        let guard = state.lock().await;
        assert_eq!(guard.project.run_sessions.len(), 2);
        assert_eq!(guard.project.show_definitions.len(), 2);
        let run = &guard.project.run_sessions[0];
        assert_eq!(run.id, original.id);
        assert!(!overlay_connected(&guard.project));
        assert_eq!(
            run.revisions.program_revision,
            original.revisions.program_revision
        );
        assert_eq!(
            guard.project.show_definitions[0].id,
            original.show_definition_id
        );
        assert_eq!(run.program_snapshot.as_ref(), Some(&committed));
    }

    #[tokio::test]
    async fn live_running_blocks_project_open_before_disk_access() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        state.lock().await.project.run_sessions[0].live_state =
            cuecanvas_model::LiveState::LiveRunning;
        let before = state.lock().await.project.clone();
        let response = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/project/open")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"packageDir":temp_package_dir("not-opened")}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(state.lock().await.project, before);
    }

    #[tokio::test]
    async fn invalid_run_selection_is_atomic() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let before = state.lock().await.project.clone();
        let mut supplied = before.run_sessions[0].clone();
        supplied.id = "new-run".into();
        supplied.show_definition_id = "missing".into();
        for (id, status) in [
            ("different", StatusCode::BAD_REQUEST),
            ("new-run", StatusCode::NOT_FOUND),
        ] {
            let cmd = json!({"command":"run.open","actor":Actor::local_user(),
                "payload":{"runSessionId":id,"runSession":supplied}});
            assert_eq!(
                post_command(app.clone(), &tokens, cmd).await.status(),
                status
            );
            assert_eq!(state.lock().await.project, before);
        }
    }

    #[tokio::test]
    async fn opening_an_ambiguous_legacy_run_does_not_pick_the_first_match() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let duplicate = state.lock().await.project.run_sessions[0].clone();
        let cmd = json!({"command":"run.open","actor":Actor::local_user(),
            "payload":{"runSessionId":duplicate.id}});
        state.lock().await.project.run_sessions.push(duplicate);
        let before = state.lock().await.project.clone();
        assert_eq!(
            post_command(app(state.clone()), &tokens, cmd)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(state.lock().await.project, before);
    }

    #[tokio::test]
    async fn invalid_show_edits_are_atomic_and_silent() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        commit_demo_program(app.clone(), &tokens).await;
        let before = state.lock().await.project.clone();
        let show = &before.show_definitions[0];
        let mut output = show.output_targets[0].clone();
        let mut no_id = output.clone();
        no_id.id.clear();
        output.stage.height = 0;
        let mut cue = show.cue_sheet.cues[0].clone();
        cue.id = " ".into();
        let mut events = state.lock().await.event_tx.subscribe();
        let mut ids: Vec<_> = show
            .cue_sheet
            .cues
            .iter()
            .map(|cue| cue.id.clone())
            .collect();
        ids.push(ids[0].clone());
        for (command, payload) in [
            (
                "project.createShow",
                json!({"name":"Invalid","stage":{"width":0,"height":1080}}),
            ),
            (
                "show.updateStage",
                json!({"stage":{"width":1920,"height":0}}),
            ),
            ("show.updateOutputTarget", json!({"outputTarget":output})),
            ("show.updateOutputTarget", json!({"outputTarget":no_id})),
            ("cue.upsert", json!({"cue":cue})),
            ("cue.reorder", json!({"cueIds":ids})),
            ("cue.reorder", json!({"cueIds":["missing"]})),
        ] {
            let request = json!({"actor":Actor::local_user(),"command":command,
                "expectedRevision":show.revision,"payload":payload});
            let response = post_command(app.clone(), &tokens, request).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{command}");
            assert_eq!(state.lock().await.project, before, "{command}");
        }
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        ids.pop();
        ids.reverse();
        let valid = json!({"actor":Actor::local_user(),"command":"cue.reorder",
            "expectedRevision":show.revision,"payload":{"cueIds":ids}});
        assert_eq!(
            post_command(app, &tokens, valid).await.status(),
            StatusCode::OK
        );
        let guard = state.lock().await;
        let updated = &guard.project.show_definitions[0];
        assert_eq!(updated.revision, show.revision + 1);
        assert_eq!(
            updated
                .cue_sheet
                .cues
                .iter()
                .map(|cue| &cue.id)
                .collect::<Vec<_>>(),
            ids.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            guard.project.run_sessions[0].program_snapshot,
            before.run_sessions[0].program_snapshot
        );
    }

    #[tokio::test]
    async fn reorder_preserves_ambiguous_legacy_cues() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let ids = {
            let mut guard = state.lock().await;
            let cues = &mut guard.project.show_definitions[0].cue_sheet.cues;
            let ids: Vec<_> = cues.iter().map(|cue| cue.id.clone()).collect();
            cues.push(cues[0].clone());
            ids
        };
        let before = state.lock().await.project.clone();
        let request =
            json!({"actor":Actor::local_user(),"command":"cue.reorder","payload":{"cueIds":ids}});
        assert_eq!(
            post_command(app(state.clone()), &tokens, request)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(state.lock().await.project, before);
    }

    #[tokio::test]
    async fn command_route_rejects_stale_revision() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(connected_state_with_tokens(tokens.clone()));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "show.updateStage",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": 999,
                            "idempotencyKey": "stale-stage",
                            "payload": { "stage": { "width": 1280, "height": 720 } }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn command_route_blocks_edits_while_live_running() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(connected_state_with_tokens(tokens.clone()));

        let transition_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "live.transition",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": null,
                            "idempotencyKey": "go-live",
                            "payload": { "liveState": "liveRunning" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(transition_response.status(), StatusCode::OK);

        let edit_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "show.updateStage",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": null,
                            "idempotencyKey": "blocked-stage",
                            "payload": { "stage": { "width": 1280, "height": 720 } }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(edit_response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn live_start_is_blocked_by_preflight_errors() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(state_with_tokens(tokens.clone()));

        let transition_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "live.transition",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": null,
                            "idempotencyKey": "blocked-live-start",
                            "payload": { "liveState": "liveRunning" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(transition_response.status(), StatusCode::CONFLICT);
        let body: Value = response_json(transition_response).await;
        assert!(body["error"].as_str().unwrap().contains("preflight errors"));
    }

    #[tokio::test]
    async fn preflight_route_marks_warning_overrides_by_value_hash() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        {
            let mut state = state.lock().await;
            state.project.run_sessions[0].overlay_health = HealthStatus {
                status: HealthLevel::Warning,
                messages: vec!["first warning".to_string()],
            };
        }
        let app = app(state.clone());

        let preflight_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/preflight")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight_response.status(), StatusCode::OK);
        let preflight: PreflightState = response_json(preflight_response).await;
        let warning = preflight
            .groups
            .warnings
            .iter()
            .find(|item| item.rule_id == "output.healthWarning")
            .unwrap();
        let warning_key = warning.warning_key.clone().unwrap();
        let value_hash = warning.value_hash.clone().unwrap();

        let override_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/commands")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "command": "warningOverride.upsert",
                            "actor": { "kind": "user", "user_id": "local-user" },
                            "expectedRevision": null,
                            "idempotencyKey": "override-health-warning",
                            "payload": {
                                "warningKey": warning_key,
                                "valueHash": value_hash
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(override_response.status(), StatusCode::OK);

        let overridden_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/preflight")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let overridden: PreflightState = response_json(overridden_response).await;
        assert!(
            overridden
                .groups
                .warnings
                .iter()
                .any(|item| item.rule_id == "output.healthWarning" && item.overridden)
        );

        {
            let mut state = state.lock().await;
            state.project.run_sessions[0].overlay_health.messages =
                vec!["changed warning".to_string()];
        }
        let changed_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/preflight")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let changed: PreflightState = response_json(changed_response).await;
        assert!(
            changed
                .groups
                .warnings
                .iter()
                .any(|item| item.rule_id == "output.healthWarning" && !item.overridden)
        );
    }

    #[tokio::test]
    async fn asset_route_requires_overlay_token_and_serves_package_assets() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let package_dir = temp_package_dir("asset-route");
        let image_dir = package_dir.join("assets/images");
        fs::create_dir_all(&image_dir).unwrap();
        fs::write(image_dir.join("cat.png"), b"fake png").unwrap();
        {
            let mut state = state.lock().await;
            state.package_dir = Some(package_dir.clone());
        }
        let app = app(state);

        let unauthorized_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-cat-photo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized_response.status(), StatusCode::UNAUTHORIZED);

        let asset_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-cat-photo?token=test-overlay-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(asset_response.status(), StatusCode::OK);
        assert_eq!(asset_response.headers()["content-type"], "image/png");
        assert_eq!(
            to_bytes(asset_response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            b"fake png"
        );

        let _ = fs::remove_dir_all(package_dir);
    }

    #[tokio::test]
    async fn asset_and_font_routes_require_overlay_token_and_match_asset_kind() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let package_dir = temp_package_dir("asset-font-route");
        let image_dir = package_dir.join("assets/images");
        let font_dir = package_dir.join("assets/fonts");
        fs::create_dir_all(&image_dir).unwrap();
        fs::create_dir_all(&font_dir).unwrap();
        fs::write(image_dir.join("cat.png"), b"fake png").unwrap();
        fs::write(font_dir.join("inter.woff2"), b"fake font").unwrap();
        {
            let mut state = state.lock().await;
            state.package_dir = Some(package_dir.clone());
            state.project.show_definitions[0].assets.push(Asset {
                id: "font-inter".to_string(),
                kind: AssetKind::Font,
                path: "assets/fonts/inter.woff2".to_string(),
                origin: Origin::system(),
                extensions: BTreeMap::new(),
            });
        }
        let app = app(state);

        let editor_asset_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/asset-cat-photo")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(editor_asset_response.status(), StatusCode::UNAUTHORIZED);

        let font_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/fonts/font-inter?token=test-overlay-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(font_response.status(), StatusCode::OK);
        assert_eq!(font_response.headers()["content-type"], "font/woff2");
        assert_eq!(
            to_bytes(font_response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            b"fake font"
        );

        let image_as_font_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/fonts/asset-cat-photo?token=test-overlay-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(image_as_font_response.status(), StatusCode::NOT_FOUND);

        let font_as_asset_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/font-inter?token=test-overlay-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(font_as_asset_response.status(), StatusCode::NOT_FOUND);

        let _ = fs::remove_dir_all(package_dir);
    }

    #[tokio::test]
    async fn command_persists_a_recovery_candidate_without_another_save() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let app = app(state.clone());
        let package = temp_package_dir("command-autosave");
        let manual = state.lock().await.project.clone();
        save_project_package(&package, &manual).unwrap();
        state.lock().await.package_dir = Some(package.clone());
        let mut events = state.lock().await.event_tx.subscribe();
        let clear = json!({"command":"live.clear","actor":Actor::local_user(),
            "payload":{"outputTargetId":"output-program-obs"},"idempotencyKey":"clear-autosave"});
        assert_eq!(
            post_command(app.clone(), &tokens, clear.clone())
                .await
                .status(),
            StatusCode::OK
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut scheduled = false;
            loop {
                if let RuntimeEvent::AutosaveChanged { payload, .. } = events.recv().await.unwrap()
                {
                    if payload["status"] == "scheduled" {
                        scheduled = true;
                        continue;
                    }
                    assert!(scheduled);
                    assert_eq!(payload["status"], "saved");
                    break;
                }
            }
        })
        .await
        .unwrap();
        let bytes = fs::read(package.join("autosave").join(autosave::SNAPSHOT)).unwrap();
        let recovered: ProjectPackage = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(recovered, state.lock().await.project);
        assert_eq!(load_project_package(&package).unwrap(), manual);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/recovery/candidates")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response_json::<Value>(response).await;
        assert!(
            body["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|candidate| candidate["kind"] == "latest.runtime")
        );
        assert_eq!(
            post_command(app, &tokens, clear).await.status(),
            StatusCode::OK
        );
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        fs::remove_dir_all(package).unwrap();
    }

    #[tokio::test]
    async fn runtime_save_and_open_recover_latest_program_snapshot() {
        let tokens = RuntimeTokens::for_tests();
        let source_app = app(connected_state_with_tokens(tokens.clone()));
        let committed = commit_demo_program(source_app.clone(), &tokens).await;
        let package_dir = temp_package_dir("runtime-recovery");

        let save_response = source_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/project/save")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "packageDir": package_dir.to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_response.status(), StatusCode::OK);
        assert!(
            package_dir
                .join("autosave/latest.program-snapshot.json")
                .exists()
        );

        let recovery_app = app(Arc::new(Mutex::new(RuntimeState::new(
            demo_project(),
            tokens.clone(),
        ))));
        let open_response = recovery_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/project/open")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "packageDir": package_dir.to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(open_response.status(), StatusCode::OK);

        let retry = post_command(
            recovery_app.clone(),
            &tokens,
            json!({
                "command": "live.take",
                "actor": Actor::local_user(),
                "idempotencyKey": "route-test-take",
                "payload": {
                    "outputTargetId": committed.output_target_id,
                    "previewSnapshotId": committed.source_preview_snapshot_id,
                    "previewRevision": 1,
                    "expectedProgramRevision": 0
                }
            }),
        )
        .await;
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(
            response_json::<RuntimeCommandResponse>(retry).await.result,
            json!(committed)
        );
        let project_response = recovery_app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/project")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let recovered: ProjectPackage = response_json(project_response).await;
        assert!(!overlay_connected(&recovered));
        let recovered_program = recovered.run_sessions[0]
            .program_snapshot
            .as_ref()
            .expect("saved package should recover the latest ProgramSnapshot");
        assert_eq!(recovered_program.id, committed.id);
        assert_eq!(recovered_program.program_revision, 1);

        let _ = fs::remove_dir_all(package_dir);
    }

    #[tokio::test]
    async fn runtime_data_import_requires_editor_token_and_preserves_program_snapshot() {
        let tokens = RuntimeTokens::for_tests();
        let app = app(connected_state_with_tokens(tokens.clone()));
        let committed = commit_demo_program(app.clone(), &tokens).await;

        let overlay_import_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/data/import")
                    .header("x-cuecanvas-overlay-token", &tokens.overlay_token)
                    .header("content-type", "application/json")
                    .body(Body::from(data_import_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(overlay_import_response.status(), StatusCode::UNAUTHORIZED);

        let import_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/data/import")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(data_import_payload().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import_response.status(), StatusCode::OK);
        let report: DataImportReport = response_json(import_response).await;
        assert_eq!(report.imported_rows, 1);

        let project_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/project")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let project: ProjectPackage = response_json(project_response).await;
        let show = &project.show_definitions[0];
        assert_eq!(
            show.typed_entities.people[0].display_name,
            "Imported Speaker"
        );
        assert_eq!(
            show.data_tables
                .iter()
                .find(|table| table.entity_type == cuecanvas_model::EntityType::People)
                .unwrap()
                .rows[0]["displayName"],
            json!("Imported Speaker")
        );

        let program = project.run_sessions[0].program_snapshot.as_ref().unwrap();
        assert_eq!(program.id, committed.id);
        assert_eq!(
            program.resolved_data["instance-main-lower-third.primaryText"],
            json!("Cat")
        );
    }

    async fn commit_demo_program(app: Router, tokens: &RuntimeTokens) -> ProgramSnapshot {
        let preview_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/preview/cue-001")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_response.status(), StatusCode::OK);
        let preview: PreviewSnapshot = response_json(preview_response).await;

        let take_response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/live/take")
                    .header("x-cuecanvas-editor-token", &tokens.editor_token)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "outputTargetId": "output-program-obs",
                            "previewSnapshotId": preview.id,
                            "previewRevision": preview.preview_revision,
                            "expectedProgramRevision": 0,
                            "idempotencyKey": "route-test-take"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(take_response.status(), StatusCode::OK);
        response_json(take_response).await
    }

    fn data_import_payload() -> Value {
        json!({
            "entityType": "people",
            "sourceName": "people.csv",
            "format": "csv",
            "content": "name,role\nImported Speaker,Host\n",
            "mappings": [
                { "source": "name", "target": "displayName" },
                { "source": "role", "target": "role" }
            ],
            "replaceExisting": true
        })
    }

    fn obs_setup_payload(password: &str) -> Value {
        json!({
            "connection": {
                "host": "127.0.0.1",
                "port": 4455,
                "password": password,
                "mock": true
            },
            "desired": {
                "sceneName": "CueCanvas Graphics",
                "sourceName": "CueCanvas Program",
                "url": "http://example.invalid/stale-tokenized-url",
                "stage": { "width": 1, "height": 1 },
                "shutdownWhenNotVisible": false,
                "refreshWhenActive": false,
                "customCss": "html, body { margin: 0; background: transparent; overflow: hidden; }"
            }
        })
    }

    #[tokio::test]
    async fn run_creation_reports_the_live_connection_in_its_response() {
        let tokens = RuntimeTokens::for_tests();
        let state = connected_state_with_tokens(tokens.clone());
        let response = post_command(
            app(state.clone()),
            &tokens,
            json!({
                "command":"run.create", "actor":Actor::local_user(), "payload":{}
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = response_json::<RuntimeCommandResponse>(response).await;
        let guard = state.lock().await;
        assert_eq!(response.result, json!(guard.project.run_sessions[0]));
        assert!(overlay_connected(&guard.project));
        assert_eq!(
            response.revision,
            guard.project.run_sessions[0].revisions.runtime_revision
        );
    }

    #[test]
    fn overlay_reloads_only_broadcast_first_join_and_last_departure() {
        let mut state = RuntimeState::default();
        let mut events = state.event_tx.subscribe();
        state.overlay_joined();
        let revision = state.project.run_sessions[0].revisions.runtime_revision;
        assert!(
            matches!(events.try_recv(), Ok(RuntimeEvent::OverlayConnectionChanged { payload, .. }) if payload["state"] == "connected")
        );
        state.overlay_joined();
        state.overlay_left();
        assert!(overlay_connected(&state.project));
        assert_eq!(
            revision,
            state.project.run_sessions[0].revisions.runtime_revision
        );
        assert!(events.try_recv().is_err());
        state.overlay_left();
        assert!(!overlay_connected(&state.project));
        assert!(
            matches!(events.try_recv(), Ok(RuntimeEvent::OverlayConnectionChanged { payload, revision: r, .. }) if payload["state"] == "disconnected" && r == revision + 1)
        );
        state.overlay_joined();
        assert!(overlay_connected(&state.project));
        assert_eq!(
            revision + 2,
            state.project.run_sessions[0].revisions.runtime_revision
        );
    }

    fn overlay_ws_request(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .unwrap()
    }

    async fn response_json<T: DeserializeOwned>(response: Response<Body>) -> T {
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    fn temp_package_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cuecanvas-{label}-{}.cuecanvas",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn connected_state_with_tokens(tokens: RuntimeTokens) -> SharedRuntimeState {
        let mut state = RuntimeState::new(demo_project(), tokens);
        state.overlay_joined();
        Arc::new(Mutex::new(state))
    }
}
