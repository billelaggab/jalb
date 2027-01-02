# Jalb User Guide

## Download something
1. Paste a link into the top field and press **Add** (or press Enter).
2. Jalb fetches a preview of the link: title, uploader, duration, thumbnail
   and the available qualities.
3. Choose options: a video quality (or **Best available**), **Audio only**,
   **Subtitles**, or **Full playlist**.
4. Press **Download** (or press Enter with the same link) to add the task to
   the list. Jalb picks an engine and starts downloading.
5. Watch progress, speed and time left on the download card.

Large direct HTTP files from servers that support ranges are downloaded in
parallel segments and resume from where each segment stopped. Servers without
range support, or files without a stable validator, use one connection.

If the link cannot be previewed, Jalb shows the error with **Retry** and
**Add anyway** buttons; **Add anyway** downloads with the current options.
**Dismiss** closes the preview. Starting another link replaces the preview.

Video downloads prefer MP4 (H.264 video + AAC audio) for compatibility. If a
site or requested quality has no MP4 streams, Jalb falls back to the best
available format, which may be WebM. Audio-only downloads are converted to MP3.
Subtitles are requested in English, Arabic and French when the site provides
them. Playlists download in full only when **Full playlist** is enabled;
otherwise only the single item is downloaded.

URLs must be full `http` or `https` addresses. Invalid links show an error
under the field and the text stays in place so you can fix it.

## Filters

The sidebar filters the list: **All**, **Active**, **Completed** and
**Failed**. Cancelled downloads appear under **All**.

## Controls

| Action | Result |
|---|---|
| Pause | Stops and keeps what was downloaded |
| Resume | Continues if the site supports it, otherwise restarts |
| Cancel | Stops and deletes partial files; running or paused tasks ask for confirmation first, queued tasks are cancelled directly |
| Try again | Tries a failed download again |
| Play video | Opens a completed file with the system default player |
| Open folder | Opens the folder containing the completed file in the system file manager |
| Remove from list | Removes a finished task from history; the file stays on disk |

## Settings

Open the settings button in the top bar to change:

- **Language:** English, العربية or Français. Arabic switches the layout to
  right-to-left.
- **Theme:** System, Light or Dark.
- **Downloads folder:** use **Browse folder** to pick a folder with the
  system dialog, then press **Apply folder** to save it. Leave the field empty
  to use the system Downloads folder.
- **Concurrent downloads:** from 1 to 16 at the same time.
- **Speed limit:** in KiB/s, or empty for no limit.
- **External tools:** shows whether `yt-dlp`, `ffmpeg` and `gallery-dl` were
  found on `PATH` or in the local tools folder, with the version when known.
  On Windows the machine and user `Path` entries from the registry are used as
  well, so a new terminal is not required after adding a folder to `PATH`.
  Tools can also be placed in `%LOCALAPPDATA%\jalb\Jalb\tools`.
  `yt-dlp` and `gallery-dl` are downloaded automatically when missing, from
  their official GitHub and Codeberg releases. Every download is checked with
  SHA-256 before it is installed; if a check or download fails, the previous
  version stays in place and the row shows **Try again**. Use **Update** to
  check for a newer release, and **Cancel** to stop a download in progress.
  `ffmpeg` is detected only and must be installed separately.

## Legal use
Download only content you own or have permission to download.
