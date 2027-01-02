use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

/// Unique identifier of a download task.
pub type TaskId = i64;

/// Lifecycle status of a download task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Fetching,
    Downloading,
    Processing,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    /// State transitions allowed by the internal API.
    pub fn can_transition_to(self, next: Status) -> bool {
        use Status::*;
        matches!(
            (self, next),
            (Queued, Fetching | Paused | Cancelled)
                | (Fetching, Downloading | Paused | Failed | Cancelled)
                | (
                    Downloading,
                    Processing | Completed | Paused | Failed | Cancelled
                )
                | (Processing, Completed | Paused | Failed | Cancelled)
                | (Paused, Queued | Cancelled)
                | (Failed, Queued)
        )
    }

    /// Statuses in which the engine may be running.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Status::Fetching | Status::Downloading | Status::Processing
        )
    }

    /// Statuses that have no outgoing transitions.
    pub fn is_finished(self) -> bool {
        matches!(self, Status::Completed | Status::Cancelled)
    }

    /// Whether the task can be removed from history.
    pub fn is_removable(self) -> bool {
        matches!(self, Status::Completed | Status::Failed | Status::Cancelled)
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Fetching => "fetching",
            Status::Downloading => "downloading",
            Status::Processing => "processing",
            Status::Paused => "paused",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => Status::Queued,
            "fetching" => Status::Fetching,
            "downloading" => Status::Downloading,
            "processing" => Status::Processing,
            "paused" => Status::Paused,
            "completed" => Status::Completed,
            "failed" => Status::Failed,
            "cancelled" => Status::Cancelled,
            _ => return None,
        })
    }
}

/// Engine that performs the download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Ytdlp,
    Http,
    Gallery,
}

impl EngineKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            EngineKind::Ytdlp => "ytdlp",
            EngineKind::Http => "http",
            EngineKind::Gallery => "gallery",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        Some(match value {
            "ytdlp" => EngineKind::Ytdlp,
            "http" => EngineKind::Http,
            "gallery" => EngineKind::Gallery,
            _ => return None,
        })
    }
}

/// Options attached to a single task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Options {
    /// Destination folder. `None` uses the global setting or the system Downloads folder.
    pub output_dir: Option<PathBuf>,
    /// Quality selector such as `best`, `1080p`, `720p` or `audio`.
    pub quality: Option<String>,
    /// Download audio only.
    pub audio_only: bool,
    /// Download subtitles when available.
    pub subtitles: bool,
    /// Allow downloading full playlists.
    pub playlist: bool,
    /// Force a specific engine instead of automatic selection.
    pub engine: Option<EngineKind>,
}

/// Error code sent to the UI. Raw details stay in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidUrl,
    Network,
    SiteRefused,
    Unsupported,
    ToolMissing,
    ToolUpdate,
    ToolChecksum,
    ProcessFailed,
    Io,
    Database,
    Cancelled,
    Unknown,
}

impl ErrorCode {
    /// Translation key used by the UI for this error code.
    pub fn message_key(self) -> &'static str {
        match self {
            ErrorCode::InvalidUrl => "error.invalid_url",
            ErrorCode::Network => "error.network",
            ErrorCode::SiteRefused => "error.site_refused",
            ErrorCode::Unsupported => "error.unsupported",
            ErrorCode::ToolMissing => "error.tool_missing",
            ErrorCode::ToolUpdate => "error.tool_update",
            ErrorCode::ToolChecksum => "error.tool_checksum",
            ErrorCode::ProcessFailed => "error.process_failed",
            ErrorCode::Io => "error.io",
            ErrorCode::Database => "error.database",
            ErrorCode::Cancelled => "error.cancelled",
            ErrorCode::Unknown => "error.unknown",
        }
    }
}

/// Error returned by an engine or the manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskError {
    pub code: ErrorCode,
    pub details: Option<String>,
}

impl TaskError {
    pub fn new(code: ErrorCode, details: impl Into<String>) -> Self {
        Self {
            code,
            details: Some(details.into()),
        }
    }

    pub fn code(code: ErrorCode) -> Self {
        Self {
            code,
            details: None,
        }
    }
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.details {
            Some(details) => write!(f, "{:?}: {}", self.code, details),
            None => write!(f, "{:?}", self.code),
        }
    }
}

impl std::error::Error for TaskError {}

/// Progress snapshot for a task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub done_bytes: u64,
    pub total_bytes: Option<u64>,
    /// Bytes per second.
    pub speed_bps: Option<f64>,
    /// Estimated seconds remaining.
    pub eta_secs: Option<u64>,
    /// Human-readable stage, for example `download` or `merge`.
    pub stage: Option<String>,
    /// Completed items for galleries or playlists.
    pub items_done: Option<u64>,
    pub items_total: Option<u64>,
}

impl Progress {
    /// Fraction between 0 and 1 when the total size is known.
    pub fn fraction(&self) -> Option<f32> {
        if let (Some(done), Some(total)) = (self.items_done, self.items_total)
            && total > 0
        {
            return Some((done as f32 / total as f32).clamp(0.0, 1.0));
        }
        let total = self.total_bytes?;
        if total == 0 {
            return Some(0.0);
        }
        Some((self.done_bytes as f32 / total as f32).clamp(0.0, 1.0))
    }
}

/// Metadata returned by an engine probe.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub title: Option<String>,
    pub thumbnail: Option<String>,
    pub duration_secs: Option<u64>,
    pub uploader: Option<String>,
    pub formats: Vec<FormatInfo>,
}

/// One selectable format from a probe.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FormatInfo {
    pub id: String,
    pub label: String,
    pub height: Option<u32>,
    pub ext: Option<String>,
}

/// A download task as stored in the database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub url: String,
    pub title: Option<String>,
    pub engine: EngineKind,
    pub status: Status,
    pub output_path: Option<PathBuf>,
    pub options: Options,
    pub progress: Progress,
    pub error: Option<TaskError>,
    /// Unix timestamp in seconds.
    pub created_at: i64,
}

impl Task {
    /// Creates a new queued task with no id yet.
    pub fn new_queued(url: String, engine: EngineKind, options: Options) -> Self {
        Self {
            id: 0,
            url,
            title: None,
            engine,
            status: Status::Queued,
            output_path: None,
            options,
            progress: Progress::default(),
            error: None,
            created_at: now_unix(),
        }
    }
}

/// Current Unix time in seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Validates that a URL uses `http` or `https` and has a host.
pub fn parse_http_url(input: &str) -> Result<Url, TaskError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(TaskError::new(ErrorCode::InvalidUrl, "empty URL"));
    }
    let url = Url::parse(trimmed)
        .map_err(|err| TaskError::new(ErrorCode::InvalidUrl, err.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TaskError::new(
            ErrorCode::InvalidUrl,
            format!("unsupported scheme: {}", url.scheme()),
        ));
    }
    if url.host_str().is_none() {
        return Err(TaskError::new(ErrorCode::InvalidUrl, "missing host"));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_transitions_match_internal_api() {
        use Status::*;
        assert!(Queued.can_transition_to(Fetching));
        assert!(Queued.can_transition_to(Paused));
        assert!(Queued.can_transition_to(Cancelled));
        assert!(!Queued.can_transition_to(Downloading));
        assert!(!Queued.can_transition_to(Completed));

        assert!(Fetching.can_transition_to(Downloading));
        assert!(Fetching.can_transition_to(Paused));
        assert!(Fetching.can_transition_to(Failed));
        assert!(Fetching.can_transition_to(Cancelled));

        assert!(Downloading.can_transition_to(Processing));
        assert!(Downloading.can_transition_to(Completed));
        assert!(Downloading.can_transition_to(Paused));
        assert!(Downloading.can_transition_to(Failed));
        assert!(Downloading.can_transition_to(Cancelled));

        assert!(Processing.can_transition_to(Completed));
        assert!(Processing.can_transition_to(Paused));
        assert!(Processing.can_transition_to(Failed));
        assert!(Processing.can_transition_to(Cancelled));

        assert!(Paused.can_transition_to(Queued));
        assert!(Paused.can_transition_to(Cancelled));
        assert!(!Paused.can_transition_to(Downloading));

        assert!(Failed.can_transition_to(Queued));
        assert!(!Failed.can_transition_to(Completed));

        for finished in [Completed, Cancelled] {
            for next in [
                Queued,
                Fetching,
                Downloading,
                Processing,
                Paused,
                Completed,
                Failed,
                Cancelled,
            ] {
                assert!(!finished.can_transition_to(next));
            }
        }
    }

    #[test]
    fn status_db_roundtrip() {
        for status in [
            Status::Queued,
            Status::Fetching,
            Status::Downloading,
            Status::Processing,
            Status::Paused,
            Status::Completed,
            Status::Failed,
            Status::Cancelled,
        ] {
            assert_eq!(Status::from_db_str(status.as_db_str()), Some(status));
        }
        assert_eq!(Status::from_db_str("bogus"), None);
    }

    #[test]
    fn engine_db_roundtrip() {
        for engine in [EngineKind::Ytdlp, EngineKind::Http, EngineKind::Gallery] {
            assert_eq!(EngineKind::from_db_str(engine.as_db_str()), Some(engine));
        }
        assert_eq!(EngineKind::from_db_str("other"), None);
    }

    #[test]
    fn url_validation_rejects_non_http() {
        assert!(parse_http_url("https://example.com/video").is_ok());
        assert!(parse_http_url("  http://example.com/file.zip  ").is_ok());
        assert_eq!(
            parse_http_url("file:///etc/passwd").unwrap_err().code,
            ErrorCode::InvalidUrl
        );
        assert_eq!(
            parse_http_url("javascript:alert(1)").unwrap_err().code,
            ErrorCode::InvalidUrl
        );
        assert_eq!(parse_http_url("").unwrap_err().code, ErrorCode::InvalidUrl);
    }

    #[test]
    fn progress_fraction() {
        let p = Progress {
            done_bytes: 50,
            total_bytes: Some(200),
            ..Default::default()
        };
        assert_eq!(p.fraction(), Some(0.25));
        let unknown = Progress {
            done_bytes: 50,
            ..Default::default()
        };
        assert_eq!(unknown.fraction(), None);
    }
}
