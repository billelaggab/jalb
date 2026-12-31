# Internal API

The UI and the download manager communicate only through commands and events
(`src/core/events.rs`). The manager is the single source of truth: the UI sends
intentions and updates its state from events, never optimistically.

## Commands (UI → Manager)

| Command | Effect |
|---|---|
| `Add { url, options }` | Validate the URL and create a task in `Queued` |
| `Pause(id)` | Stop the task, keep partial files |
| `Resume(id)` | Return a paused task to `Queued` |
| `Cancel(id)` | Stop the task, delete partial files |
| `Retry(id)` | Return a failed task to `Queued` |
| `Remove(id)` | Remove a finished task from history, keep the file |
| `UpdateSettings(settings)` | Normalize, save and apply settings, then emit `SettingsChanged` |

`Remove` is only accepted for finished tasks (`Completed`, `Failed`,
`Cancelled`) that are no longer stopping and are so far kept on disk. It never
deletes downloaded files.

`UpdateSettings` clamps out-of-range values, ignores unknown languages and
themes, saves `config.toml` when a config path is configured, applies the new
speed limit and concurrency limit, and dispatches queued work when more slots
are available.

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

The UI translates error codes with `ErrorCode::message_key()`. Error codes are
`invalid_url`, `network`, `site_refused`, `unsupported`, `tool_missing`,
`process_failed`, `io`, `database`, `cancelled` and `unknown`. Raw details go to
the log.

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
- The core emits codes and data, never translated text. URLs, paths and file
  names are treated as untrusted display data and rendered LTR inside RTL
  layouts.

## Adding an engine

1. Implement the `Engine` trait in `src/engines/`.
2. Register it in the engine selector.
3. Stop all work when the `CancellationToken` fires.
4. Add tests for output parsing and cancellation.
