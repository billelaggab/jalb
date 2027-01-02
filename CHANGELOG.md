# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Project plan and detailed design documents
- README, developer and user documentation
- Contribution guidelines
- Apache-2.0 license
- Core task model, error codes and the command/event internal API
- Download manager with queue, concurrency limit, pause, resume, cancel,
  retry, remove and startup recovery
- SQLite task storage with migrations and settings persistence
- `yt-dlp`, `gallery-dl` and HTTP engines behind the `Engine` trait; the HTTP
  engine resumes with `Range` and `If-Range`
- Parallel segmented HTTP downloads: files of at least 4 MiB with a strong
  validator and range support use up to four connections, save per-segment
  positions in the `.part.meta` sidecar for resume, and fall back to a single
  stream when ranges or validators do not match
- Process helpers that pass arguments as lists, use a job object / process
  group on cancellation and never go through a shell
- In-app download and update of `yt-dlp` and `gallery-dl` from official
  GitHub/Codeberg releases with streamed progress, SHA-256 verification,
  atomic replacement that keeps the old binary on failure or cancel, release
  metadata caching, automatic install of missing tools at startup, and manual
  update, cancel and retry controls in settings; `ffmpeg` stays detected-only
  and `deno` remains manual
- `Command::UpdateTool`, `Command::CancelTool`, `Event::ToolsUpdated` and
  `ToolState`/`ToolInfo`/`ToolStatus` in the internal API, plus
  `ErrorCode::ToolUpdate` and `ErrorCode::ToolChecksum`
- External tool detection (`yt-dlp`, `ffmpeg`, `gallery-dl`)
- GPUI main window: top bar with URL input, URL validation errors, filter
  sidebar with counts, task cards with progress, details, status icon and
  label, per-task controls, empty states and a settings panel
- Settings panel for language, theme, destination folder, concurrency, speed
  limit and tool status with version, progress and install/update/cancel/retry
  buttons; cancel confirmation when a partial file would be deleted, direct
  cancel for queued tasks
- **Browse folder** button in settings that opens the system folder picker to
  fill the downloads folder field before applying it
- **Play video** and **Open folder** buttons on completed download cards
- URL preview: `Command::Preview`/`Command::CancelPreview` and
  `Event::PreviewReady`/`Event::PreviewFailed`, with metadata probing in the
  manager, bounded local thumbnail caching (15 second timeout, 5 MiB limit,
  image content types only) and stale-request cleanup
- Preview panel in the UI showing loading, error with **Retry**/**Add anyway**,
  title, uploader, duration, thumbnail, quality choices from probed formats,
  and **Audio only**, **Subtitles** and **Full playlist** options
- Brand theme tokens for light and dark themes in `src/ui/theme.rs`
- Translations for English, Arabic and French (`locales/`) with RTL layout
  support and LTR isolation for URLs and paths
- Offline tests for translation key and placeholder parity, Arabic script
  coverage, lookup of every key in every language and RTL/LTR direction
- `gpui-base`, `gpui-kit-assets` and `gpui_platform` dependencies for RTL
  layout, icons and window bootstrap

### Changed
- Core API extended with `Event::Snapshot`, `Event::Updated`,
  `Event::SettingsChanged` and `Command::UpdateSettings`; `Event::Failed`
  carries only the error code and details, and `Command::Remove` keeps the
  downloaded file
- Video downloads prefer MP4 (H.264 video + AAC audio) and only fall back to
  other containers such as WebM when MP4 is not available

### Fixed
- Register the full icon catalog (`gpui_kit_assets::AllAssets`) so every
  Lucide icon referenced by the UI resolves at runtime
- Force `yt-dlp` to write UTF-8 output so titles and paths containing
  non-ASCII characters are reported correctly on Windows
- Re-read the machine and user `Path` values from the Windows registry when
  looking up `yt-dlp`, `ffmpeg` and `gallery-dl`, so tools added after the
  terminal or app started are still detected
