//! A catalogue of wire types. Each command property describes its payload.
use cuecanvas_protocol::*;
use schemars::{JsonSchema, schema_for};
use serde_json::Value;
use std::{fs, path::Path};

#[derive(JsonSchema)]
#[allow(dead_code)]
struct CommandPayloads {
    #[serde(rename = "project.createShow")]
    project_create_show: CreateShowPayload,
    #[serde(rename = "show.updateStage")]
    show_update_stage: UpdateStagePayload,
    #[serde(rename = "show.updateOutputTarget")]
    show_update_output_target: UpdateOutputTargetPayload,
    #[serde(rename = "run.create")]
    run_create: serde_json::Value,
    #[serde(rename = "run.open")]
    run_open: RunSessionPayload,
    #[serde(rename = "cue.upsert")]
    cue_upsert: CuePayload,
    #[serde(rename = "cue.delete")]
    cue_delete: DeleteCuePayload,
    #[serde(rename = "cue.reorder")]
    cue_reorder: ReorderCuesPayload,
    #[serde(rename = "cue.bulkGenerate")]
    cue_bulk_generate: BulkGenerateCuesPayload,
    #[serde(rename = "cue.previewStill")]
    cue_preview_still: CueStillRequestPayload,
    #[serde(rename = "templateInstance.upsert")]
    template_instance_upsert: TemplateInstancePayload,
    #[serde(rename = "templateInstance.delete")]
    template_instance_delete: DeleteTemplateInstancePayload,
    #[serde(rename = "entity.upsert")]
    entity_upsert: TypedEntityPayload,
    #[serde(rename = "entity.delete")]
    entity_delete: DeleteTypedEntityPayload,
    #[serde(rename = "data.import")]
    data_import: DataImportPayload,
    #[serde(rename = "warningOverride.upsert")]
    warning_override_upsert: WarningOverridePayload,
    #[serde(rename = "live.transition")]
    live_transition: LiveStateTransitionPayload,
    #[serde(rename = "live.previewCue")]
    live_preview_cue: PreviewCuePayload,
    #[serde(rename = "live.take")]
    live_take: TakePayload,
    #[serde(rename = "live.clear")]
    live_clear: EmergencyLivePayload,
    #[serde(rename = "live.blackout")]
    live_blackout: EmergencyLivePayload,
    #[serde(rename = "live.restore")]
    live_restore: EmergencyLivePayload,
    #[serde(rename = "live.testPattern")]
    live_test_pattern: TestPatternPayload,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
struct RuntimeContract {
    commands: CommandPayloads,
    envelope: RuntimeCommandEnvelope,
    response: RuntimeCommandResponse,
    event: RuntimeEvent,
    health: HealthResponse,
    preflight: PreflightState,
    persistence_request: ProjectPersistenceRequest,
    persistence_response: ProjectPersistenceResponse,
    cue_still: CueStillPayload,
}

#[test]
fn runtime_contract_matches_editor_snapshot() {
    let schema = serde_json::to_value(schema_for!(RuntimeContract)).unwrap();
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/editor/src/runtime.schema.json");
    if std::env::var("UPDATE_RUNTIME_SCHEMA").as_deref() == Ok("1") {
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&schema).unwrap()),
        )
        .unwrap();
        return;
    }
    let snapshot: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(
        schema == snapshot,
        "Runtime contract changed. See docs/runtime-api.md to regenerate and review the diff."
    );
}
