# Storage

## Locations

Paths are resolved with the `directories` crate, never hard-coded.

| Data | Location |
|---|---|
| Database | Application data directory |
| Settings (`config.toml`) | Application config directory |
| Logs, tools and tool release cache | Application local data directory (`tools/` and `tool-releases/`) |

## Schema

```sql
CREATE TABLE downloads (
    id          INTEGER PRIMARY KEY,
    url         TEXT NOT NULL,
    title       TEXT,
    engine      TEXT NOT NULL,
    status      TEXT NOT NULL,
    output_path TEXT,
    options     TEXT,              -- JSON
    total_bytes INTEGER,
    done_bytes  INTEGER NOT NULL DEFAULT 0,
    error       TEXT,              -- JSON: code and details
    created_at  INTEGER NOT NULL   -- Unix seconds
);
```

- `status`: `queued`, `fetching`, `downloading`, `processing`, `paused`,
  `completed`, `failed`, `cancelled`
- `engine`: `ytdlp`, `http`, `gallery`

Parallel HTTP download segment positions and validators are stored in the
`.part.meta` JSON sidecar next to the `.part` file, not in SQLite.

## Migrations

The schema version is stored in `PRAGMA user_version`. Each change is a new
migration applied in a transaction. Released migrations are never edited.

## Default settings

```toml
download_dir = ""          # empty = system Downloads folder
max_concurrent = 3
speed_limit_kbps = 0       # 0 = unlimited
theme = "system"           # system, light, dark
language = "en"            # en, ar, fr
```