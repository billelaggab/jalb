# Internal API

## Commands (UI → Manager)

| Command | Effect |
|---|---|
| `Add { url, options }` | Create a task in `Queued` |
| `Pause(id)` | Stop the task, keep partial files |
| `Resume(id)` | Return a paused task to `Queued` |
| `Cancel(id)` | Stop the task, delete partial files |
| `Retry(id)` | Return a failed task to `Queued` |
| `Remove(id)` | Remove a finished task from history, keep the file |

## Events (Manager → UI)

| Event | Meaning |
|---|---|
| `Added(task)` | A task was created |
| `StatusChanged(id, status)` | State transition |
| `Progress(id, progress)` | Throttled progress update |
| `Failed(id, error)` | Status is now `Failed`; `error` holds a code and details |
| `Removed(id)` | Task left the list |

The UI translates error codes. Raw details go to the log.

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

## Adding an engine

1. Implement the `Engine` trait in `src/engines/`.
2. Register it in the engine selector.
3. Stop all work when the `CancellationToken` fires.
4. Add tests for output parsing and cancellation.