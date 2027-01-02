# Jalb: Project Plan

## 1. Overview

A desktop application written in Rust with a GPUI interface. It takes a URL,
determines its type and downloads it with the appropriate engine.

**Target platforms (initial assumption):** Windows, Linux and macOS.

**Out of scope:** DRM bypass, cloud sync and user accounts.

## 2. Requirements

### Functional
- Add one URL or several at once.
- Preview title, thumbnail and qualities before downloading.
- A queue with a limited number of concurrent downloads.
- Pause, resume, cancel and retry.
- Audio-only downloads, subtitles and playlists.
- Searchable download history.
- Interface in English (default), Arabic and French.

### Non-functional
- The UI never freezes during any operation.
- The queue is restored after the app closes or crashes.
- URLs are never passed through a shell.
- Understandable error messages with a detailed log.

## 3. Tech Stack

| Purpose | Tool |
|---|---|
| UI | `gpui`, `gpui-component`, `gpui-base` (RTL layout), `gpui-kit-assets`, `gpui_platform` |
| Async runtime | `tokio` |
| HTTP | `reqwest` |
| JSON | `serde`, `serde_json` |
| Settings file | `toml` |
| Localization | `rust-i18n` |
| Database | `rusqlite` |
| Subprocess management | `process-wrap` |
| System paths | `directories` |
| File names | `sanitize-filename` |
| Errors and logging | `anyhow`, `thiserror`, `tracing`, `tracing-subscriber` |

External tools: `yt-dlp` (video and audio), `ffmpeg` and `ffprobe` (media
processing), `deno` (full YouTube support), `gallery-dl` (image galleries).

Pin compatible versions of `gpui` and `gpui-component`.

## 4. Architecture

```
UI (GPUI)
   │ commands      ▲ events
   ▼               │
Download manager (Tokio) ── SQLite
   │
   ├── yt-dlp
   ├── HTTP
   └── gallery-dl
```

The UI never downloads anything itself.

```
src/
├── main.rs    # bootstrap: paths, Tokio runtime, GPUI window
├── lib.rs     # library crate shared with tests
├── ui/        # main_window, theme
├── core/      # manager, state, events
├── engines/   # mod, process, ytdlp, http, gallery, ffmpeg
├── storage/   # db, config
└── tools/     # tool detection
```

## 5. Internal Design

Task states and transitions are defined in [Internal API](INTERNAL_API.md), and
the schema in [Storage](DATABASE.md).

### Engine selection
1. Known image gallery site → `gallery-dl`.
2. Direct file (based on `Content-Type`) → HTTP.
3. Anything else → `yt-dlp`, with a clear message if unsupported.

The user can override the engine.

### Pause and resume
- **yt-dlp:** terminate the process and its children; rerun to resume, which
  continues from partial files if the site supports it.
- **HTTP:** `Range` with `If-Range`; restart if the server replies `200`.

## 6. User Interface

- **Top bar:** URL field, add button, settings button.
- **Preview panel:** title, uploader, duration, thumbnail, quality choices,
  audio-only, subtitles, playlist and a download button; retry and add-anyway
  when the lookup fails.
- **Sidebar:** All, Active, Completed, Failed.
- **List:** thumbnail, title, progress, speed, time remaining, controls.
- **Settings:** language, concurrent downloads, speed limit, folder, theme,
  tool updates.

Visual rules are in [Brand Identity](BRAND.md).

## 7. Implementation Phases

### Phase 0: Setup and validation
- [x] Create the project and open a GPUI window
- [x] Test Arabic text, input and RTL layout on every target platform
  (Windows verified manually; offline tests cover locale key parity, Arabic
  script coverage, translation lookup and RTL/LTR direction selection)
- [x] Set up `rust-i18n` with three languages
- [x] Connect Tokio with GPUI

**Done when:** a window runs on all target platforms.

### Phase 1: Prototype
- [x] URL field and download button
- [x] Run `yt-dlp` and show its progress

**Done when:** a full video can be downloaded from the UI.

### Phase 2: Queue
- [x] Download manager and task states
- [x] Concurrency, pause and cancel
- [x] Persist the queue in SQLite

**Done when:** tasks are restored after a restart.

### Phase 3: Options
- [x] URL preview
- [x] Quality, audio, subtitles and playlists
- [x] Settings page with language selection

### Phase 4: Files and images
- [x] HTTP engine with resume
- [x] `gallery-dl` integration
- [x] Parallel segmented downloading

### Phase 5: Release
- [x] Tool download and update with SHA-256 verification (`yt-dlp` and
  `gallery-dl`; `ffmpeg` stays detected and `deno` remains manual)
- [ ] Installers for each platform
- [ ] Test on clean machines

## 8. Testing
See [Testing](TESTING.md).

## 9. Risks

| Risk | Mitigation |
|---|---|
| Sites change and downloads break | Update `yt-dlp` from the app |
| GPUI API changes | Pin versions and isolate UI code |
| Weak Arabic or RTL support | Verify in Phase 0 |
| Subprocesses survive after exit | Terminate process groups |
| Tool licenses | Review before distribution |

## 10. Future Features
Browser extension, clipboard monitoring, scheduling, clip trimming, and torrent
support via `librqbit`.