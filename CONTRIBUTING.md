# Contributing

Thank you for your interest in the project. It is currently in the planning
stage, so design feedback is as valuable as code.

## Ways to contribute
- Report bugs
- Suggest features
- Improve the documentation
- Submit code

## Reporting bugs
Open an issue and include:
- Operating system and version
- App, `yt-dlp` and `ffmpeg` versions
- Steps to reproduce
- Expected and actual behavior
- Relevant log lines

Remove cookies, tokens and private links before posting.

## Suggesting features
Describe the problem first, then your proposed solution. Features that bypass
DRM will not be accepted.

## Submitting code

1. Set up your environment: [Development Setup](docs/SETUP.md).
2. For large changes, open an issue first.
3. Fork the repository and create a branch, such as `feat/pause-resume` or
   `fix/progress-parsing`.
4. Make your change and add tests.
5. Run the checks:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

6. Open a pull request that explains what changed and why.

## Code guidelines
- Keep UI code in `src/ui/`, and never block the UI thread.
- Pass process arguments as a list, never through a shell.
- Avoid `unwrap()` on external input.
- Update the documentation when behavior changes.
- Add user-visible changes to [CHANGELOG.md](CHANGELOG.md).

## Commit messages
Follow [Conventional Commits](https://www.conventionalcommits.org/):

```
feat: add audio-only download
fix: handle unknown total size
docs: update setup steps
```