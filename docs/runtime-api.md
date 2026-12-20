# Runtime API

The runtime binds to `127.0.0.1` and exposes local-only HTTP and WebSocket
endpoints for the editor, overlay, and host app.

## Implemented In The First Slice

- `GET /health`
- `GET /api/project`
- `GET /api/preflight`
- `GET /api/runtime/health`
- `GET /api/recovery/candidates`
- `POST /api/project/save`
- `POST /api/project/open`
- `POST /api/commands`
- `POST /api/data/import`
- `POST /api/live/preview/:cueId`
- `POST /api/live/take`
- `POST /api/live/clear`
- `POST /api/live/blackout`
- `POST /api/live/restore`
- `GET /api/overlay/program/snapshot`
- `GET /assets/:assetId`
- `GET /fonts/:fontId`
- `GET /editor`
- `GET /editor/*path`
- `GET /overlay/program`
- `WS /ws/editor`
- `WS /ws/overlay/program`

## Local Tokens

The runtime creates separate local tokens when it starts:

- editor token: required for project reads, package open/save, and all live
  mutation commands.
- overlay token: required for read-only overlay HTML, asset/font, snapshot, and
  WebSocket endpoints.

Editor requests can pass `Authorization: Bearer <editor-token>` or
`X-CueCanvas-Editor-Token: <editor-token>`. Overlay requests can pass
`X-CueCanvas-Overlay-Token: <overlay-token>` or a `?token=<overlay-token>`
query, which is the expected OBS Browser Source form. Overlay asset and font
URLs also use the overlay query token. Overlay credentials are not accepted by
project or live mutation routes.

## Command Rules

Every mutating command must include or derive:

- actor
- expected revision where relevant
- idempotency key for live operations
- target RunSession and OutputTarget
- validation through the Runtime state actor

Overlay routes are read-only and must never expose project mutation commands.

Take is blocked when show or preview preflight produces an Error. The current
slice includes blocking disconnected-output and stale/mismatched-preview checks.

## Editor command contract

Send an envelope to `POST /api/commands` with the editor token. For example,
to clear the Program output, use a unique key and reuse it only for retries.

```json
{
  "actor": { "kind": "user", "user_id": "local-user" },
  "command": "live.clear",
  "idempotencyKey": "clear-example-1",
  "payload": { "outputTargetId": "output-program-obs" }
}
```

When editing a show, pass its current revision in `expectedRevision` and its
ID in `payload.showDefinitionId` where supported. An unknown ID returns 404.
A stale revision returns 409. Reload the project before retrying that edit.

The [schema snapshot](../apps/editor/src/runtime.schema.json) catalogues the
command envelope, payloads, response, events, preflight and persistence types.
Use `definitions.CommandPayloads.properties` to look up a payload by command
name. The root groups schemas for comparison and is never sent over HTTP.
Generic JSON fields such as `response.result` remain unconstrained.

When changing the dispatcher, update the command list in
[the contract test](../crates/cuecanvas-protocol/tests/runtime_contract.rs).
Regenerate the snapshot from Rust and review the diff.

```sh
nix develop -c env UPDATE_RUNTIME_SCHEMA=1 cargo test -p cuecanvas-protocol --test runtime_contract
nix fmt -- apps/editor/src/runtime.schema.json
nix run .#check
nix run .#test
```

The Rust test checks the JSON structure in CI. The editor derives command
names from the snapshot at compile time. For `entity.upsert`, both the
editor and runtime exercise [the same fixtures](../fixtures/entity-upsert.json).

## Show edit validation

Stage width and height must be positive, including when creating a show or
editing an output target. Cue and output target IDs cannot be blank.

Send every current cue ID exactly once in `cue.reorder` with `payload.cueIds`.
Missing, unknown or repeated IDs return 400. If the stored sheet itself
contains duplicate IDs, the command returns 409 and preserves all entries.
Rejected edits do not advance revisions, log operations or change Program.

## Run selection

Creating a show starts a uniquely identified run in Setup. Send `run.open`
with a `runSessionId` to select an existing run and its show together. When
supplying a full `runSession`, its ID must match the requested ID and its
show must exist. A run cannot be moved between shows.

Live commands and warning overrides target the active run. An explicit
inactive run ID returns 409. Project and run switches are blocked during
LiveRunning. If a legacy package contains duplicate run IDs, opening an
ambiguous ID returns 409 without changing the selection.

When creating or selecting a run or opening a package, Runtime derives
the active output connection from live overlay sockets. A saved connection
cannot authorise a new Take. Selection preserves Program and its revision.
The first socket opens the connection and the last socket closes it.
Runtime accepts a render acknowledgement only when the last snapshot sent
on that socket matches the active Program ID and the reported revision
matches its Program revision.

## Data Import Route

`POST /api/data/import` is an editor-token-only route for People, Sessions, and
Sponsors CSV/TSV import. It accepts a typed entity target, source name, format,
raw content, column mappings, and a `replaceExisting` flag:

```json
{
  "entityType": "people",
  "sourceName": "people.csv",
  "format": "csv",
  "content": "name,role\nAda Lovelace,Speaker\n",
  "mappings": [
    { "source": "name", "target": "displayName" },
    { "source": "role", "target": "role" }
  ],
  "replaceExisting": true
}
```

Imports update the typed entity collections and reflect the same rows into the
internal `DataTable` representation. Data import is an edit operation only; it
does not mutate an existing `ProgramSnapshot`.

## Persistence Routes

`POST /api/project/save` and `POST /api/project/open` both accept:

```json
{
  "packageDir": "/path/to/show.cuecanvas"
}
```

The runtime only accepts package directories whose final path component ends in
`.cuecanvas`. Save uses the package writer, including atomic JSON writes,
extension registry output, and autosave copies of the latest run/program
snapshots.

The package writer uses the split MVP package layout:

- root `project.json` contains project metadata, settings, extension metadata,
  and references to show/run files.
- `show-definitions/*.json` stores `ShowDefinition` payloads.
- `run-sessions/*.json` stores `RunSession` payloads.
- `autosave/` stores latest project/show/run files, latest and retained Program
  snapshots, `command-log.jsonl`, and `recovery-info.json`.
- local tokens and OBS passwords are not written to package JSON.

## Preflight Route

`GET /api/preflight` returns grouped editor-facing preflight state with
`errors`, `warnings`, `infos`, scope/source labels, allowlisted fix actions,
warning override keys, value hashes, and override status. Warning overrides are
bound to the current value hash; when the underlying preflight value changes,
the warning is active again.

## WebSocket Behavior

`WS /ws/editor` requires the editor token and broadcasts runtime events such as
`previewChanged` and `programChanged`. The editor treats these as notifications
and reloads authoritative state from Runtime.

`WS /ws/overlay/program` requires the overlay token, marks the Program overlay
as connected, immediately sends the latest `ProgramSnapshot`, and broadcasts
future Program snapshots after Take, Clear, Blackout, or Restore. Overlay
clients send:

```json
{
  "event": "overlay.rendered",
  "programRevision": 1
}
```

Runtime records this as overlay health/ack state.

## Background recovery snapshots

After a package has been saved or opened, successful editor mutations queue
a full project snapshot at `autosave/latest.runtime.json`. This includes the
active run, Program, retained Program and the operation log. A single writer
coalesces pending changes to the same package, flushes a temporary file and
renames it into place. It runs off the command path. Replayed operations and
read-only cue stills do not schedule writes.

Editor WebSocket clients receive `autosaveChanged` with `ready` on package
selection, `scheduled` on mutation and `saved` or `failed` when work finishes.
On SIGTERM or Ctrl-C the runtime stops accepting requests and waits for
in-flight edits and queued recovery writes. An unresolved write failure
causes a non-zero exit. The macOS host waits for exit before restarting
or quitting. A forced kill cannot guarantee the last edit reached disk.

An unsaved project reports `notConfigured`. A failed write also emits
`runtimeError`. The editor displays a warning until the next successful
write or package selection.

`GET /api/recovery/candidates` lists the snapshot as `latest.runtime`.
The writer keeps one previous compatible snapshot in
`autosave/previous.runtime.json` with its original modification time.
If the latest file is missing, unreadable or incompatible, the editor labels
a usable previous version as a fallback. Only snapshots newer than the manual
save qualify. An error writing the backup is logged and the latest write
still proceeds.

On the first queued write after a package selection, the writer removes
regular files named `runtime-<UUIDv4>.tmp` that are at least 24 hours old in
the autosave directory. It skips symbolic links and subdirectories.

Opening a package loads the explicit save. The editor also receives an
optional `offer` from the candidates endpoint when a different, readable
full snapshot is newer than `project.json` and matches the project ID,
format version and active show/run. Linked recovery files are skipped.
The runtime holds that version in memory for the current selection.

Editors can send `POST /api/recovery/select` with the returned `offerId`
and a `choice` of `saved` or `autosave`. Use the value of `offer.id` for
`offerId`. The response is 204. Each choice is single-use. Another edit,
save or open expires the offer and a stale selection returns 409.
Keeping the explicit save leaves the recovery file available on reopen.

Restoring updates the editor and connected Program overlays without
writing the manual save. A running live session blocks restoration.
Recovered armed or running sessions enter Recovering. Review the output
and save explicitly to keep the recovered version. A forced shutdown
can interrupt a pending write.
