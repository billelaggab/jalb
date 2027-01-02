# Internal API

The UI and the download manager communicate only through commands and events
(`src/core/events.rs`). The manager is the single source of truth: the UI sends
intentions and updates its state from events, never optimistically.

## Commands (UI → Manager)

| Command | Effect |
|---|---|
| `Add { url, options }` | Validate the URL and create a task in `Queued` |
| `Preview { request_id, url }` | Probe a URL for metadata and a cached thumbnail |
| `CancelPreview { request_id }` | Stop the in-flight preview and delete its cache |
| `Pause(id)` | Stop the task, keep partial files |
| `Resume(id)` | Return a paused task to `Queued` |
| `Cancel(id)` | Stop the task, delete partial files |
| `Retry(id)` | Return a failed task to `Queued` |
| `Remove(id)` | Remove a finished task from history, keep the file |
| `UpdateSettings(settings)` | Normalize, save and apply settings, then emit `SettingsChanged` |
| `UpdateTool(tool)` | Fetch fresh official release metadata and install or update a managed tool |
| `CancelTool(tool)` | Stop an in-flight tool update and delete its temporary file |

`Remove` is only accepted for finished tasks (`Completed`, `Failed`,
`Cancelled`) that are no longer stopping and are so far kept on disk. It never
deletes downloaded files.

`Preview` validates the URL with the same rule as `Add` and selects the engine
with default options. The manager probes the URL in a worker, then downloads
the thumbnail (when present) into a local cache folder so the UI never performs
network I/O. Thumbnail downloads accept `http`/`https` only, use a 15 second
timeout, reject more than 5 MiB and only accept `image/png`, `image/jpeg`,
`image/webp` or `image/gif` responses; a thumbnail problem never fails the
preview. A new `Preview` supersedes the previous one and each preview or
shutdown deletes the previously cached thumbnail. Events carry the
`request_id`; results for cancelled or superseded requests are dropped and
their cached files removed. `CancelPreview` is ignored when its `request_id` is
not the active preview.

`UpdateSettings` clamps out-of-range values, ignores unknown languages and
themes, saves `config.toml` when a config path is configured, applies the new
speed limit and concurrency limit, and dispatches queued work when more slots
are available.

Tool management covers `yt-dlp` and `gallery-dl`; `ffmpeg` stays detected-only
from the tools folder and `PATH`, and `deno` is still manual. At startup the
manager detects all three tools in a worker (running `--version` without a
shell for managed tools) and emits `ToolsUpdated`. When a managed tool is
missing, automatic install starts if enabled: it uses a validated cached
release or fetches the latest official metadata. `UpdateTool` always fetches
fresh metadata, compares the numeric version with the installed one, and
reports `UpToDate` when no newer release exists. Release metadata comes only
from `api.github.com/repos/yt-dlp/yt-dlp/releases/latest` and
`codeberg.org/api/v1/repos/mikf/gallery-dl/releases/latest`; every URL,
redirect and asset name is checked against an official host allowlist over
HTTPS. The asset is streamed to a temporary file in the tools folder (capped at
256 MiB), verified against the release SHA-256 digest or checksum file, and
atomically replaces the installed binary only after verification. Failures and
cancellation delete the temporary file and keep the previous binary intact.
One update per tool runs at a time; both managed tools may run concurrently.
Shutdown cancels all in-flight updates.

## Events (Manager → UI)

| Event | Meaning |
|---|---|
| `Snapshot(Vec<Task>)` | Full task list sent once when the manager starts, oldest first |
| `Added(task)` | A task was created |
| `Updated(task)` | Metadata, output path or recovered progress changed |
| `StatusChanged(id, status)` | State transition |
| `Progress(id, progress)` | Throttled progress update |
| `Failed(id, error)` | Status is now `Failed`; `error` holds a code and details |
| `Removed(id)` | Task left the list |
| `SettingsChanged(settings)` | Settings were saved and applied |
| `PreviewReady { request_id, info, thumbnail }` | Preview metadata; `thumbnail` is a local cached image path, if any |
| `PreviewFailed { request_id, error }` | Preview lookup failed with a code and details |
| `ToolsUpdated(status)` | Detection or update state of `yt-dlp`, `ffmpeg` and `gallery-dl` |

The UI translates error codes with `ErrorCode::message_key()`. Error codes are
`invalid_url`, `network`, `site_refused`, `unsupported`, `tool_missing`,
`tool_update`, `tool_checksum`, `process_failed`, `io`, `database`,
`cancelled` and `unknown`. Raw details go to the log.

## State transitions

| From | Allowed next states |
|---|---|
| `Queued` | `Fetching`, `Paused`, `Cancelled` |
| `Fetching` | `Downloading`, `Paused`, `Failed`, `Cancelled` |
| `Downloading` | `Processing`, `Completed`, `Paused`, `Failed`, `Cancelled` |
| `Processing` | `Completed`, `Paused`, `Failed`, `Cancelled` |
| `Paused` | `Queued`, `Cancelled` |
| `Failed` | `Queued` |
| `Completed`, `Cancelled` | None |

Invalid commands are ignored and logged.

## UI rules

- The main view lives in `src/ui/main_window.rs` and owns only view state: the
  task list received through events, the echoed settings, the active filter,
  the open settings panel and the pending cancel confirmation.
- Filtering is done in the UI: `Active` shows tasks that are not `Completed`,
  `Failed` or `Cancelled`; `Cancelled` tasks appear only under `All`.
- Cancelling a `Queued` task deletes nothing and is sent directly. Cancelling a
  running or `Paused` task can delete a partial file, so the card asks for
  confirmation before sending `Cancel`.
- Settings are never changed locally: the UI sends `UpdateSettings` with a
  modified copy and waits for `SettingsChanged`. The echo updates the language,
  directional layout, theme, folder field and speed field.
- Submitting the URL field validates it locally, then sends `Preview` with a
  fresh request id instead of adding immediately. The preview panel shows a
  loading state, a failed state with **Retry** and **Add anyway**, or the ready
  state with metadata, thumbnail and the download options (quality from the
  probed format heights, audio only, subtitles, full playlist). **Download**
  and a second submit of the same previewed URL send `Add` with those options.
  Stale `request_id` events are ignored, a new preview cancels the in-flight
  request, and dismissing a loading preview sends `CancelPreview`.
- The core emits codes and data, never translated text. URLs, paths and file
  names are treated as untrusted display data and rendered LTR inside RTL
  layouts.
- External tool rows show name, version when known, an icon with translated
  state label, download progress while downloading, and translated error text
  when failed. Buttons send `UpdateTool` (**Install**, **Update**, **Try
  again**) or `CancelTool` (**Cancel**); the UI never downloads or hashes files
  itself.

## Adding an engine

1. Implement the `Engine` trait in `src/engines/`.
2. Register it in the engine selector.
3. Stop all work when the `CancellationToken` fires.
4. Add tests for output parsing and cancellation.
