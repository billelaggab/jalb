# Jalb: Detailed Design

This document explains how the application in [PLAN.md](PLAN.md) works and why.

## 1. The Core Idea

The user pastes a link and gets a file. The sources differ widely: video pages,
large direct files and image galleries. No single tool is best at all of them,
so Jalb is a **coordinator**: it picks an engine, monitors it and presents the
result uniformly. It relies on `yt-dlp` because sites change constantly, and on
`ffmpeg` because video and audio are often served separately.

## 2. Layers

The **UI** displays state and sends the user's intentions. The **core** decides
what runs and when. The **engines** download. When the user clicks "Pause", the
UI sends a command and changes only after the manager confirms it. This keeps
one source of truth and makes the core testable without a window.

```rust
enum Command {
    Add { url: String, options: Options },
    Preview { request_id: u64, url: String },
    CancelPreview { request_id: u64 },
    Pause(TaskId),
    Resume(TaskId),
    Cancel(TaskId),
    Retry(TaskId),
    Remove(TaskId),
    UpdateSettings(Settings),
}

enum Event {
    Snapshot(Vec<Task>),
    Added(Task),
    Updated(Task),
    StatusChanged(TaskId, Status),
    Progress(TaskId, Progress),
    Failed(TaskId, TaskError),
    Removed(TaskId),
    SettingsChanged(Settings),
    PreviewReady {
        request_id: u64,
        info: MediaInfo,
        thumbnail: Option<PathBuf>,
    },
    PreviewFailed { request_id: u64, error: TaskError },
}
```

See [Internal API](INTERNAL_API.md) for the exact semantics.

## 3. Concurrency

GPUI has its own executor and its UI thread must not block, while `reqwest` and
`tokio::process` need Tokio. Tokio therefore runs on separate threads, connected
by a command channel and an event channel. A task created with `cx.spawn`
receives events, updates the list `Entity` and calls `cx.notify()`.

Progress is throttled, for example to four updates per second per task. Status
changes are sent immediately and never dropped.

## 4. The Journey of a URL

1. **Validation:** only `http` and `https` URLs are accepted.
2. **Preview:** the UI sends `Preview`; the manager probes the URL in a worker,
   caches the thumbnail locally and returns `PreviewReady` or `PreviewFailed`.
   The UI shows title, uploader, duration, thumbnail and quality choices, plus
   audio-only, subtitles and full-playlist controls. A failed lookup can be
   retried or added anyway. Stale responses are ignored by `request_id`.
3. **Queueing:** **Download** sends `Add` with the chosen `Options`; the task
   is saved as `Queued`. A `Semaphore` limits concurrency.
4. **Fetching:** `yt-dlp -J` returns metadata. Most fields are optional.
5. **Selection:** the requested quality, audio-only, subtitle and playlist
   flags select the `yt-dlp` arguments; non-video engines use the defaults.
6. **Downloading:** the engine reads progress line by line.
7. **Processing:** merging or conversion.
8. **Completion:** the final path is saved and the user is notified.

## 5. Engines

The engine is chosen at run time, so the trait uses `async_trait`.

```rust
#[async_trait]
trait Engine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn set_speed_limit(&self, kbps: u32);
    async fn probe(&self, url: &Url, cancel: &CancellationToken) -> Result<MediaInfo>;
    async fn download(
        &self,
        task: &Task,
        events: mpsc::UnboundedSender<EngineEvent>,
        cancel: CancellationToken,
    ) -> Result<PathBuf>;
    async fn cleanup_partials(&self, task: &Task);
}
```

### yt-dlp
Progress uses a fixed `--progress-template`. The total size may be unknown.
Separate video and audio downloads appear as two stages. The final path comes
from `--print after_move:filepath` together with `--progress`. `stdout` and
`stderr` are read in parallel so the process does not stall.

### HTTP
Data is written to a `.part` file and renamed when complete. Resuming uses
`Range` and `If-Range` with a strong `ETag` or `Last-Modified`. A `206` reply
continues; a `200` reply restarts. Parallel segments are used only when ranges
are supported and the size is known, with a limited number of connections:
files of at least 4 MiB with a strong validator are split across at most four
connections. Each segment's next offset is saved in the `.part.meta` JSON
sidecar next to the `.part` file, so resume state needs no database table. A
`200` reply, a mismatched validator or an unexpected `Content-Range` stops the
other segments and restarts the file as a single stream.

### gallery-dl
Progress is counted in completed files; the total may be unknown.

### ffmpeg
`yt-dlp` calls it for merging. Jalb calls it directly for trimming and
conversion, reading `-progress pipe:1`.

## 6. Pausing and Cancelling

Pausing terminates the whole process group (a Job Object on Windows) and keeps
partial files. Cancelling also deletes them, after the processes have exited.

## 7. Storage and Recovery

SQLite runs in WAL mode and only the manager writes to it. Status is saved
immediately and progress every few seconds. At startup, tasks left in
`Fetching`, `Downloading` or `Processing` become `Paused`. HTTP resume relies on
the actual partial file size, or per-segment records in the `.part.meta`
sidecar for parallel downloads.

## 8. Security

URLs and site metadata are untrusted. Arguments are passed without a shell, with
`--` before the URL. File names are sanitized and existing files are not
overwritten without permission. Downloading and updating `yt-dlp` and
`gallery-dl` is done in the manager: release metadata and assets come only from
official GitHub and Codeberg endpoints over HTTPS, redirects are checked
against the same host allowlist, and the SHA-256 digest from the official
release is verified before the binary atomically replaces the old version.
Failed or cancelled downloads leave the previous binary intact and remove the
temporary file. `ffmpeg` is detected from the tools folder or `PATH` and must
be installed separately. Cookies and tokens are never logged.

## 9. Error Handling

Temporary network errors are retried with increasing delays, a limited number of
times. Permanent errors are shown clearly. Outdated tool errors suggest an
update. The original error is kept in the log.

## 10. Order of Phases

The biggest risks come first: Arabic and RTL in GPUI, and Tokio integration.
Then one complete path from URL to file, then the queue, then options and
engines, and finally packaging.

## 11. Localization

UI strings live in `locales/` (`en.yml`, `ar.yml`, `fr.yml`). English is the
default and fallback; Arabic and French are selected in settings. The core sends
error codes and data, and the UI translates them. Arabic also requires a
right-to-left layout: the language sets the global `LayoutDirection`, and layout
helpers mirror through `gpui-base` while icons, URLs, paths and code stay LTR.

The UI uses the brand theme tokens from `src/ui/theme.rs`; views never hard-code
colours. Status is always shown with an icon and a translated label next to its
colour, and icon-only buttons carry a tooltip and an accessibility label.
Settings changes are applied only after the manager echoes `SettingsChanged`.
See [Internal API](INTERNAL_API.md) for the command and event contract.
