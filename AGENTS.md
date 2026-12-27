# AGENTS.md

Instructions for AI coding agents working on this repository.

## Project
Jalb is a desktop downloader written in Rust with a GPUI interface. It runs
`yt-dlp`, `ffmpeg` and `gallery-dl` as external processes and downloads direct
files over HTTP.

The project is in planning. Check what actually exists before assuming that a
module or feature is implemented.

## Commands
Run these before declaring a task done, once the Cargo project exists:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Do not run `cargo test -- --ignored` unless asked; those tests use real
websites.

## Architecture rules
- `src/ui/`: GPUI code only. No downloads, file I/O or database access.
- `src/core/`: task management. Must not depend on GPUI.
- `src/engines/`: one module per engine, behind the `Engine` trait.
- The UI and core communicate only through commands and events.
- The core sends error codes and data, never translated text.
- Never block the UI thread. Tokio runs on separate threads.
- Only the download manager writes to the database.

## Security rules
- Pass process arguments as a list, never through a shell.
- Put `--` before URLs passed to external tools.
- Treat URLs, site metadata and file names as untrusted.
- Never log cookies or tokens.
- Do not add DRM bypass features.

## Code conventions
- No `unwrap()` on external input.
- Code, comments and documentation are written in English.
- Use Conventional Commits.

## UI, brand and languages
Follow [Brand Identity](docs/BRAND.md) for all UI work.
- The product name is "Jalb" (Arabic: "جَلْب"). Use `jalb` for the crate,
  binary and paths.
- Use color tokens from one theme module; no hard-coded colors in views.
- Support light and dark themes.
- English is the default and fallback language; Arabic and French are secondary.
- Add every UI string to `locales/en.yml`, `ar.yml` and `fr.yml`.
- Check both LTR and RTL layouts.
- Never show status by color alone.

## GPUI
GPUI APIs change between versions. Check the version pinned in `Cargo.toml`
and its source before using an API; do not rely on memory.

## Ask first
- Adding a new dependency
- Changing the database schema
- Changing the version of `gpui` or `gpui-component`
- Changing the name, logo or color tokens

## When behavior changes
Update the related file in `docs/` and add an entry to `CHANGELOG.md`.

## References
- [Design](docs/DESIGN.md)
- [Internal API](docs/INTERNAL_API.md)
- [Storage](docs/DATABASE.md)
- [Testing](docs/TESTING.md)
- [Brand Identity](docs/BRAND.md)