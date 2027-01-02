# Development Setup

## 1. Rust

Install through [rustup](https://rustup.rs), then add the components:

```bash
rustup component add rustfmt clippy
```

## 2. Platform dependencies

| Platform | Needed |
|---|---|
| Windows | Visual Studio Build Tools (C++ workload) and Windows SDK |
| macOS | Xcode and its command line tools |
| Linux | C toolchain plus Wayland/X11, font and Vulkan development packages |

Linux package names differ between distributions. Follow the build
instructions in the [Zed repository](https://github.com/zed-industries/zed)
for the GPUI version you use.

## 3. External tools

Jalb downloads and updates `yt-dlp` and `gallery-dl` itself into its local
tools folder, verifying official release SHA-256 checksums. For development you
can still install them manually and put them in your `PATH`. Install `ffmpeg`
(on `PATH`, or in the local tools folder) and, for full YouTube support,
`deno` manually; those two are only detected.

## 4. Run

```bash
cargo run
RUST_LOG=debug cargo run    # verbose logs (bash/zsh)
```

In PowerShell:

```powershell
$env:RUST_LOG="debug"; cargo run
```

`RUST_LOG` requires `tracing-subscriber` with the `env-filter` feature.

## 5. Before committing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```