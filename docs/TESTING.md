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

## Key scenarios

- Server ignores `Range` and returns `200`
- File changes between pause and resume
- Connection drops mid-download
- App is killed, then restarted
- Cancel during `ffmpeg` merging leaves no process running
- Disk is full
- File names with Arabic text, very long names, reserved characters