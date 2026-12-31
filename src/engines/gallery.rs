//! `gallery-dl` engine for image galleries.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::core::state::{EngineKind, ErrorCode, MediaInfo, Progress, Task, TaskError};
use crate::engines::process::{StreamLine, run_streaming, run_to_completion, spawn_process};
use crate::engines::ytdlp::{classify_tool_failure, failed_outcome_error};
use crate::engines::{Engine, EngineEvent, SpeedLimit};
use crate::storage::config::default_download_dir;
use crate::tools::find_tool;

/// Engine that drives the external `gallery-dl` program.
pub struct GalleryDlEngine {
    program: Option<PathBuf>,
    speed: SpeedLimit,
}

impl GalleryDlEngine {
    /// Creates an engine that locates `gallery-dl` lazily.
    pub fn new() -> Self {
        Self {
            program: None,
            speed: SpeedLimit::default(),
        }
    }

    /// Creates an engine bound to an explicit program path, used by tests.
    pub fn with_program(program: PathBuf) -> Self {
        Self {
            program: Some(program),
            speed: SpeedLimit::default(),
        }
    }

    fn resolve_program(&self) -> Result<PathBuf, TaskError> {
        if let Some(program) = &self.program {
            return Ok(program.clone());
        }
        find_tool("gallery-dl").ok_or_else(|| {
            TaskError::new(
                ErrorCode::ToolMissing,
                "gallery-dl was not found on PATH or in the local tools folder",
            )
        })
    }
}

impl Default for GalleryDlEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds the argument list for a gallery download. The URL is always last,
/// after `--`.
pub fn build_args(url: &str, output_dir: &Path) -> Vec<String> {
    vec![
        "--destination".into(),
        output_dir.to_string_lossy().into_owned(),
        "--".into(),
        url.trim().to_string(),
    ]
}

/// Builds the argument list for metadata probing.
pub fn build_probe_args(url: &str) -> Vec<String> {
    vec!["-j".into(), "--".into(), url.trim().to_string()]
}

/// Counts completed files reported by gallery-dl. Lines such as `# 3/10` or
/// `# 3` advance the counter.
pub fn parse_progress_line(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix('#')?.trim();
    let first = rest.split('/').next()?.trim();
    first.parse::<u64>().ok()
}

#[async_trait]
impl Engine for GalleryDlEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Gallery
    }

    fn set_speed_limit(&self, kbps: u32) {
        self.speed.set(kbps);
    }

    async fn probe(&self, url: &Url, cancel: &CancellationToken) -> Result<MediaInfo, TaskError> {
        let program = self.resolve_program()?;
        let args = build_probe_args(url.as_str());
        let (outcome, stdout) =
            run_to_completion(&program, &args, cancel)
                .await
                .map_err(|err| {
                    TaskError::new(ErrorCode::Io, format!("failed to start gallery-dl: {err}"))
                })?;
        if outcome.cancelled {
            return Err(TaskError::code(ErrorCode::Cancelled));
        }
        if !outcome.success() {
            return Err(failed_outcome_error(&outcome));
        }
        // `gallery-dl -j` prints one JSON array per URL; reading it is best
        // effort, metadata is optional.
        let mut info = MediaInfo::default();
        for line in stdout {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                && let Some(title) = find_title(&value)
            {
                info.title = Some(title);
                break;
            }
        }
        Ok(info)
    }

    async fn download(
        &self,
        task: &Task,
        events: mpsc::UnboundedSender<EngineEvent>,
        cancel: CancellationToken,
    ) -> Result<PathBuf, TaskError> {
        let program = self.resolve_program()?;
        let output_dir = task
            .options
            .output_dir
            .clone()
            .unwrap_or_else(default_download_dir);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("create output folder: {err}")))?;

        let args = build_args(&task.url, &output_dir);
        let mut child = spawn_process(&program, &args).map_err(|err| {
            TaskError::new(ErrorCode::Io, format!("failed to start gallery-dl: {err}"))
        })?;
        let stdout = child.stdout().take();
        let stderr = child.stderr().take();

        let outcome = run_streaming(child, stdout, stderr, &cancel, |line| {
            if let StreamLine::Stdout(text) = &line
                && let Some(done) = parse_progress_line(text)
            {
                let _ = events.send(EngineEvent::Progress(Progress {
                    done_bytes: 0,
                    total_bytes: None,
                    speed_bps: None,
                    eta_secs: None,
                    stage: Some("download".into()),
                    items_done: Some(done),
                    items_total: None,
                }));
            }
        })
        .await
        .map_err(|err| {
            TaskError::new(
                ErrorCode::ProcessFailed,
                format!("gallery-dl failed: {err}"),
            )
        })?;

        if outcome.cancelled || cancel.is_cancelled() {
            return Err(TaskError::code(ErrorCode::Cancelled));
        }
        if !outcome.success() {
            return Err(failed_outcome_error(&outcome));
        }
        Ok(output_dir)
    }
}

fn find_title(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(title) = map.get("title").and_then(|v| v.as_str())
                && !title.trim().is_empty()
            {
                return Some(title.trim().to_string());
            }
            for child in map.values() {
                if let Some(title) = find_title(child) {
                    return Some(title);
                }
            }
            None
        }
        serde_json::Value::Array(items) => {
            if let [
                serde_json::Value::String(key),
                serde_json::Value::String(value),
            ] = items.as_slice()
                && key == "title"
                && !value.trim().is_empty()
            {
                return Some(value.trim().to_string());
            }
            items.iter().find_map(find_title)
        }
        _ => None,
    }
}

/// Classifies a raw error string from gallery-dl, reusing the shared rules.
pub fn classify_failure(stderr: &str, exit_code: Option<i32>) -> TaskError {
    classify_tool_failure(stderr, exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_end_with_separator_and_url() {
        let args = build_args("https://example.com/gallery", Path::new("/out"));
        assert_eq!(
            args,
            vec!["--destination", "/out", "--", "https://example.com/gallery"]
        );
        let probe = build_probe_args("https://example.com/gallery");
        assert_eq!(probe, vec!["-j", "--", "https://example.com/gallery"]);
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(parse_progress_line("# 3/10"), Some(3));
        assert_eq!(parse_progress_line("  # 12"), Some(12));
        assert_eq!(parse_progress_line("[download] 1"), None);
        assert_eq!(parse_progress_line("# done"), None);
    }

    #[test]
    fn extracts_title_from_json() {
        let json = r#"[1, [["title", "Album"]], {"title": "Picture"}]"#;
        let value: serde_json::Value = serde_json::from_str(json).expect("json");
        assert_eq!(find_title(&value).as_deref(), Some("Album"));
        let value: serde_json::Value =
            serde_json::from_str(r#"{"a": {"title": "Nested"}}"#).expect("json");
        assert_eq!(find_title(&value).as_deref(), Some("Nested"));
        assert_eq!(find_title(&serde_json::Value::Null), None);
    }

    #[test]
    fn classifies_failures() {
        assert_eq!(
            classify_failure("HTTP 403 Forbidden", Some(1)).code,
            ErrorCode::SiteRefused
        );
        assert_eq!(
            classify_failure("HTTP 404 Not Found", Some(1)).code,
            ErrorCode::Unsupported
        );
        assert_eq!(
            classify_failure("connection reset", Some(1)).code,
            ErrorCode::Network
        );
        assert_eq!(
            classify_failure("weird error", Some(1)).code,
            ErrorCode::ProcessFailed
        );
    }
}
