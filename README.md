# Jalb

A desktop downloader for videos, images and files, built with **Rust** and
**GPUI**. *Jalb* is Arabic for "fetching".

> **Status:** in planning. The features below are goals and are not yet
> implemented.

## Planned Features

- Download video and audio from sites supported by `yt-dlp`
- Download image galleries with `gallery-dl`
- Download direct files over HTTP, with resume support
- Preview title, thumbnail and available qualities
- Download queue with pause, resume, cancel and retry
- Audio-only mode, subtitles and playlists
- Persistent, searchable download history
- Interface in English (default), Arabic and French

## Requirements

- A recent stable [Rust](https://rustup.rs) toolchain
- [yt-dlp](https://github.com/yt-dlp/yt-dlp) and [ffmpeg](https://ffmpeg.org)
- [deno](https://deno.com) for full YouTube support
- [gallery-dl](https://github.com/mikf/gallery-dl) for image galleries

See [Development Setup](docs/SETUP.md) for platform-specific instructions.

## Getting Started

These commands will work once the initial code is in the repository.

```bash
git clone <repository-url>
cd jalb
cargo run --release
```

## Project Structure

```
jalb/
├── README.md
├── AGENTS.md
├── CHANGELOG.md
├── CONTRIBUTING.md
├── SECURITY.md
├── LICENSE
├── Cargo.toml
├── assets/        # Logo and fonts
├── locales/       # en, ar, fr translations
├── docs/          # Documentation
└── src/
    ├── main.rs
    ├── ui/        # GPUI views
    ├── core/      # Download manager, tasks, events
    ├── engines/   # yt-dlp, HTTP, gallery-dl, ffmpeg
    ├── storage/   # Database and settings
    └── tools/     # External tool management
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