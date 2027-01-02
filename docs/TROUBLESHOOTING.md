# Troubleshooting

| Problem | What to try |
|---|---|
| "Tool not found" | Use **Install** in settings for `yt-dlp` or `gallery-dl`; for `ffmpeg`, install it and add it to `PATH` |
| Tool download failed | Check your connection and press **Try again**; a failed SHA-256 check is reported and the old version is kept |
| A site stopped working | Press **Update** on `yt-dlp` in settings |
| YouTube formats are missing | Update `yt-dlp` and check `deno` |
| Video and audio are separate files | Check that `ffmpeg` is installed |
| HTTP 403 | The link may have expired or require sign-in |
| Resume starts from zero | The server does not support it, or the file changed |

When reporting a bug, include your OS, app and tool versions, and the log.
Remove cookies, tokens and private links first.