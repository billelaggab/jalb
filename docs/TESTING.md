# Testing

| Level | Covers | Network |
|---|---|---|
| Unit | Parsing, file names, state transitions | None |
| Integration | HTTP engine, database, manager | Local server only |
| Live | Real websites | Required, run manually |
| Manual | UI and platforms | As needed |

Live tests are marked `#[ignore]`:

```bash
cargo test                  # normal tests
cargo test -- --ignored     # live tests
```

The normal test suite runs offline. It covers URL parsing, task transitions,
manager behaviour with a fake engine, engine output parsing, the HTTP engine
against a local server, SQLite persistence and recovery, settings, tool
location, theme tokens and UI formatting helpers (bytes, ETA, filters, stage
keys, preview quality choices, option conversion, stale preview results),
translation catalogues (matching keys and placeholders across English, Arabic
and French, Arabic script coverage, and lookup of every key in every language)
and layout direction mapping (Arabic right-to-left; English and French
left-to-right). Preview tests use a fake engine and a local HTTP server and
check metadata events, cancellation and superseding by request id, thumbnail
size, content-type and status limits, local caching and cleanup. HTTP engine
tests cover single-stream resume and parallel segments: full-file assembly,
resume from saved per-segment positions, fallback to one stream when the server
ignores `Range`, restart when a segment reply has a different validator, and
keeping segment state on cancel until cleanup removes it. Tool management tests
use a local HTTP server and never touch real tools or the network: they cover
official asset selection, version comparison, checksum parsing, release
caching and URL/redirect allowlists; successful install and replacement; wrong
hash keeping the old binary and deleting the temporary file; cancellation
during download; automatic install of missing tools at startup; manual update
replacement; per-tool failure while the other succeeds; and error state with
retry. GPUI views are verified by `cargo check`/`clippy` and by manual runs.

## Arabic and RTL check

Before a release, run the app manually on Windows, macOS and Linux in Arabic
and confirm:

- The sidebar is on the right and cards mirror their controls.
- Arabic text in the input field, labels and error messages renders connected
  and right-aligned, and pasting Arabic text works.
- URLs, file paths and progress details stay left-to-right inside Arabic text.
- Switching between Arabic, English and French updates placeholders and layout
  direction without restarting.

## Key scenarios

- Server ignores `Range` and returns `200`
- File changes between pause and resume
- Connection drops mid-download
- App is killed, then restarted
- Cancel during `ffmpeg` merging leaves no process running
- Disk is full
- Tool download is cancelled or fails its SHA-256 check; the previous binary
  still works and no temporary file remains
- File names with Arabic text, very long names, reserved characters