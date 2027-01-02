# Jalb

A desktop downloader for videos, images and files, built with **Rust** and
**GPUI**. *Jalb* is Arabic for "fetching".

> **Status:** early development. The download manager, engines, storage and main
> window are implemented; see [CHANGELOG.md](CHANGELOG.md) for what changed.

## Features

Implemented:

- Download video and audio pages with `yt-dlp`
- Download image galleries with `gallery-dl`
- Download direct files over HTTP, with resume support (`Range`/`If-Range`)
- Parallel segmented HTTP downloads for large files with range support (up to
  four connections, per-segment resume)
- Download queue with a configurable concurrency limit
- Pause, resume, cancel, retry and remove from history
- Persistent download history in SQLite, restored on startup
- Settings for language, theme (light, dark, system), destination folder,
  concurrency and speed limit, plus external tool status and updates
- Automatic verified download and in-app update of `yt-dlp` and `gallery-dl`
  from official releases with SHA-256 checks
- URL preview with title, uploader, duration, thumbnail and available
  qualities
- Audio-only mode, subtitles and playlists in the UI
- Interface in English (default), Arabic and French, with RTL layout for
  Arabic

Planned:

- Searchable download history

## Requirements

- A recent stable [Rust](https://rustup.rs) toolchain
- [ffmpeg](https://ffmpeg.org) installed separately and available on `PATH`
  (or in the local tools folder)
- [deno](https://deno.com) for full YouTube support (manual)
- `yt-dlp` and [gallery-dl](https://github.com/mikf/gallery-dl) are downloaded
  and updated by Jalb from their official releases; existing installs on
  `PATH` are also detected

See [Development Setup](docs/SETUP.md) for platform-specific instructions.

## Getting Started

```bash
git clone https://github.com/billelaggab/jalb.git
cd jalb
cargo run --release
```

## Project Structure

```
jalb/
|-- README.md
|-- AGENTS.md
|-- CHANGELOG.md
|-- CONTRIBUTING.md
|-- SECURITY.md
|-- LICENSE
|-- Cargo.toml
|-- assets/        # Logo and fonts
|-- locales/       # en, ar, fr translations
|-- docs/          # Documentation
|-- src/
    |-- main.rs    # Bootstrap: paths, Tokio runtime, GPUI window
    |-- lib.rs     # Library crate shared with tests
    |-- ui/        # Main window and theme tokens (GPUI only)
    |-- core/      # Download manager, tasks, events
    |-- engines/   # yt-dlp, HTTP, gallery-dl, ffmpeg, process helpers
    |-- storage/   # Database and settings
    |-- tools/     # External tool detection and verified updates
```

## Documentation

**For users**
- [User Guide](docs/USER_GUIDE.md)
- [Troubleshooting](docs/TROUBLESHOOTING.md)

**For developers**
- [Project Plan](docs/PLAN.md)
- [Detailed Design](docs/DESIGN.md)
- [Development Setup](docs/SETUP.md)
- [Internal API](docs/INTERNAL_API.md)
- [Storage](docs/DATABASE.md)
- [Testing](docs/TESTING.md)
- [Brand Identity](docs/BRAND.md)

**For maintainers**
- [Release Checklist](docs/RELEASE.md)

## Roadmap

See the implementation phases in the [Project Plan](docs/PLAN.md).

## Contributing

Read the [Contributing Guide](CONTRIBUTING.md) before submitting a pull
request. Changes are listed in the [Changelog](CHANGELOG.md).

## Security

To report a vulnerability, follow the [Security Policy](SECURITY.md).

## Legal Notice

Only download content that you own or have permission to download. Respect
copyright laws and each website's terms of service. This project does not
support bypassing DRM.

## License

Licensed under the [Apache License 2.0](LICENSE).
