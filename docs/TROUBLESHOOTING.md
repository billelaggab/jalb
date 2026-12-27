# Troubleshooting

| Problem | What to try |
|---|---|
| "Tool not found" | Check that it is installed and in `PATH` |
| A site stopped working | Update `yt-dlp` |
| YouTube formats are missing | Update `yt-dlp` and check `deno` |
| Video and audio are separate files | Check that `ffmpeg` is installed |
| HTTP 403 | The link may have expired or require sign-in |
| Resume starts from zero | The server does not support it, or the file changed |

When reporting a bug, include your OS, app and tool versions, and the log.
Remove cookies, tokens and private links first.