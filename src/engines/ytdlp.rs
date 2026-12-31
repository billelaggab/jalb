//! `yt-dlp` engine for video and audio pages.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::core::state::{
    EngineKind, ErrorCode, FormatInfo, MediaInfo, Options, Progress, Task, TaskError,
};
use crate::engines::process::{
    ProcessOutcome, StreamLine, run_streaming, run_to_completion, spawn_process,
};
use crate::engines::{Engine, EngineEvent, SpeedLimit};
use crate::storage::config::default_download_dir;
use crate::tools::find_tool;

const DOWNLOAD_TEMPLATE_PREFIX: &str = "JALB:P|";
const POSTPROCESS_TEMPLATE_PREFIX: &str = "JALB:POST|";
const TITLE_PREFIX: &str = "JALB:T|";
const FILEPATH_PREFIX: &str = "JALB:F|";

const DOWNLOAD_PROGRESS_TEMPLATE: &str = "download:JALB:P|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s|%(progress.status)s";
const POSTPROCESS_PROGRESS_TEMPLATE: &str =
    "postprocess:JALB:POST|%(progress.postprocessor)s|%(progress.status)s";

const OUTPUT_TEMPLATE: &str = "%(title)s [%(id)s].%(ext)s";
const SUBTITLE_LANGUAGES: &str = "en,ar,fr";
const MAX_DETAIL_CHARS: usize = 300;

/// Engine that drives the external `yt-dlp` program.
pub struct YtDlpEngine {
    program: Option<PathBuf>,
    temp_root: PathBuf,
    speed: SpeedLimit,
}

impl YtDlpEngine {
    /// Creates an engine that locates `yt-dlp` lazily.
    pub fn new(temp_root: &Path) -> Self {
        Self {
            program: None,
            temp_root: temp_root.to_path_buf(),
            speed: SpeedLimit::default(),
        }
    }

    /// Creates an engine bound to an explicit program path, used by tests.
    pub fn with_program(program: PathBuf, temp_root: &Path) -> Self {
        Self {
            program: Some(program),
            temp_root: temp_root.to_path_buf(),
            speed: SpeedLimit::default(),
        }
    }

    fn temp_dir_for(&self, task_id: i64) -> PathBuf {
        self.temp_root.join(format!("ytdlp-{task_id}"))
    }

    fn resolve_program(&self) -> Result<PathBuf, TaskError> {
        if let Some(program) = &self.program {
            return Ok(program.clone());
        }
        find_tool("yt-dlp").ok_or_else(|| {
            TaskError::new(
                ErrorCode::ToolMissing,
                "yt-dlp was not found on PATH or in the local tools folder",
            )
        })
    }
}

#[async_trait]
impl Engine for YtDlpEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Ytdlp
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
                    TaskError::new(ErrorCode::Io, format!("failed to start yt-dlp: {err}"))
                })?;
        if outcome.cancelled {
            return Err(TaskError::code(ErrorCode::Cancelled));
        }
        if !outcome.success() {
            return Err(classify_tool_failure(
                &outcome.stderr_tail.join("\n"),
                outcome.exit_code(),
            ));
        }
        let json = stdout.join("\n");
        parse_probe_json(&json).map_err(|err| TaskError::new(ErrorCode::ProcessFailed, err))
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
        let temp_dir = self.temp_dir_for(task.id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("create output folder: {err}")))?;
        tokio::fs::create_dir_all(&temp_dir)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("create temp folder: {err}")))?;

        let args = build_args(
            &task.url,
            &task.options,
            &output_dir,
            &temp_dir,
            self.speed.get(),
        );
        let mut child = spawn_process(&program, &args).map_err(|err| {
            TaskError::new(ErrorCode::Io, format!("failed to start yt-dlp: {err}"))
        })?;
        let stdout = child.stdout().take();
        let stderr = child.stderr().take();

        let mut parser = OutputParser::new(&events);
        let outcome = run_streaming(child, stdout, stderr, &cancel, |line| {
            if let StreamLine::Stdout(text) = &line {
                parser.handle_line(text);
            }
        })
        .await
        .map_err(|err| TaskError::new(ErrorCode::ProcessFailed, format!("yt-dlp failed: {err}")))?;

        if outcome.cancelled || cancel.is_cancelled() {
            return Err(TaskError::code(ErrorCode::Cancelled));
        }
        if !outcome.success() {
            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            return Err(classify_tool_failure(
                &outcome.stderr_tail.join("\n"),
                outcome.exit_code(),
            ));
        }
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;

        let path = parser.filepath.ok_or_else(|| {
            TaskError::new(
                ErrorCode::ProcessFailed,
                "yt-dlp did not report an output file",
            )
        })?;
        if !path.exists() {
            return Err(TaskError::new(
                ErrorCode::ProcessFailed,
                "yt-dlp reported an output file that does not exist",
            ));
        }
        let _ = events.send(EngineEvent::Progress(Progress {
            done_bytes: 0,
            total_bytes: None,
            speed_bps: None,
            eta_secs: None,
            stage: Some("completed".into()),
            items_done: None,
            items_total: None,
        }));
        Ok(path)
    }

    async fn cleanup_partials(&self, task: &Task) {
        let dir = self.temp_dir_for(task.id);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

/// Builds the argument list for a download. The URL is always last, after `--`.
pub fn build_args(
    url: &str,
    options: &Options,
    output_dir: &Path,
    temp_dir: &Path,
    speed_limit_kbps: u32,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--encoding".into(),
        "utf-8".into(),
        "--newline".into(),
        "--no-color".into(),
        "--no-simulate".into(),
        "--progress".into(),
        "--progress-template".into(),
        DOWNLOAD_PROGRESS_TEMPLATE.into(),
        "--progress-template".into(),
        POSTPROCESS_PROGRESS_TEMPLATE.into(),
        "--print".into(),
        format!("before_dl:{TITLE_PREFIX}%(title)s"),
        "--print".into(),
        format!("after_move:{FILEPATH_PREFIX}%(filepath)s"),
        "-P".into(),
        format!("home:{}", output_dir.to_string_lossy()),
        "-P".into(),
        format!("temp:{}", temp_dir.to_string_lossy()),
        "--no-overwrites".into(),
        "-o".into(),
        OUTPUT_TEMPLATE.into(),
    ];
    if !options.playlist {
        args.push("--no-playlist".into());
    }
    let quality = options.quality.as_deref().map(str::trim).unwrap_or("");
    let audio_only = options.audio_only || quality.eq_ignore_ascii_case("audio");
    if audio_only {
        args.push("-x".into());
        args.push("--audio-format".into());
        args.push("mp3".into());
    } else {
        args.push("-f".into());
        args.push(format_selector(parse_quality_height(quality)));
    }
    if options.subtitles {
        args.push("--write-subs".into());
        args.push("--sub-langs".into());
        args.push(SUBTITLE_LANGUAGES.into());
    }
    if speed_limit_kbps > 0 {
        args.push("-r".into());
        args.push(format!("{speed_limit_kbps}K"));
    }
    args.push("--".into());
    args.push(url.trim().to_string());
    args
}

/// Builds the argument list for `yt-dlp -J` metadata probing.
pub fn build_probe_args(url: &str) -> Vec<String> {
    vec![
        "-J".into(),
        "--encoding".into(),
        "utf-8".into(),
        "--no-warnings".into(),
        "--no-playlist".into(),
        "--".into(),
        url.trim().to_string(),
    ]
}

/// Prefers MP4 (H.264 video + AAC audio) for broad player compatibility and
/// falls back to other MP4 streams, then to whatever is best available.
pub fn format_selector(height: Option<u32>) -> String {
    let height_filter = height
        .map(|value| format!("[height<=?{value}]"))
        .unwrap_or_default();
    format!(
        "bv*[vcodec^=avc1]{height_filter}+ba[acodec^=mp4a]/\
         b[vcodec^=avc1]{height_filter}/\
         bv*[ext=mp4]{height_filter}+ba[ext=m4a]/\
         b[ext=mp4]{height_filter}/\
         bv*{height_filter}+ba/b{height_filter}"
    )
}

fn parse_quality_height(quality: &str) -> Option<u32> {
    let digits = quality
        .strip_suffix('p')
        .or_else(|| quality.strip_suffix('P'))
        .unwrap_or(quality);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let height: u32 = digits.parse().ok()?;
    (height > 0).then_some(height)
}

/// Parsed progress line from a download.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadProgress {
    pub downloaded: Option<u64>,
    pub total: Option<u64>,
    pub speed: Option<f64>,
    pub eta: Option<u64>,
    pub finished: bool,
}

/// One meaningful line printed by `yt-dlp`.
#[derive(Debug, Clone, PartialEq)]
pub enum YtDlpLine {
    Title(String),
    Filepath(PathBuf),
    Download(DownloadProgress),
    Postprocess { processor: String, status: String },
}

fn parse_number(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("NA") || value.eq_ignore_ascii_case("None") {
        return None;
    }
    let parsed: f64 = value.parse().ok()?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn parse_u64(value: &str) -> Option<u64> {
    parse_number(value).map(|v| v as u64)
}

/// Parses a single stdout line. Non-protocol lines yield `None`.
pub fn parse_line(line: &str) -> Option<YtDlpLine> {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(title) = line.strip_prefix(TITLE_PREFIX) {
        let title = title.trim();
        if title.is_empty() {
            return None;
        }
        return Some(YtDlpLine::Title(title.to_string()));
    }
    if let Some(path) = line.strip_prefix(FILEPATH_PREFIX) {
        let path = path.trim();
        if path.is_empty() {
            return None;
        }
        return Some(YtDlpLine::Filepath(PathBuf::from(path)));
    }
    if let Some(rest) = line.strip_prefix(DOWNLOAD_TEMPLATE_PREFIX) {
        let fields: Vec<&str> = rest.split('|').collect();
        if fields.len() < 6 {
            return None;
        }
        let downloaded = parse_u64(fields[0]);
        let total = parse_u64(fields[1]).or_else(|| parse_u64(fields[2]));
        let speed = parse_number(fields[3]);
        let eta = parse_u64(fields[4]);
        let finished = fields[5].trim().eq_ignore_ascii_case("finished");
        return Some(YtDlpLine::Download(DownloadProgress {
            downloaded,
            total,
            speed,
            eta,
            finished,
        }));
    }
    if let Some(rest) = line.strip_prefix(POSTPROCESS_TEMPLATE_PREFIX) {
        let (processor, status) = rest.split_once('|')?;
        return Some(YtDlpLine::Postprocess {
            processor: processor.trim().to_string(),
            status: status.trim().to_string(),
        });
    }
    None
}

/// Turns protocol lines into engine events and remembers the final file path.
pub struct OutputParser<'a> {
    events: &'a mpsc::UnboundedSender<EngineEvent>,
    pub title: Option<String>,
    pub filepath: Option<PathBuf>,
    progress: Progress,
    last_stage: Option<String>,
}

impl<'a> OutputParser<'a> {
    pub fn new(events: &'a mpsc::UnboundedSender<EngineEvent>) -> Self {
        Self {
            events,
            title: None,
            filepath: None,
            progress: Progress {
                stage: Some("download".into()),
                ..Default::default()
            },
            last_stage: Some("download".into()),
        }
    }

    pub fn handle_line(&mut self, line: &str) {
        match parse_line(line) {
            Some(YtDlpLine::Title(title)) => {
                self.title = Some(title.clone());
                let _ = self.events.send(EngineEvent::Title(title));
            }
            Some(YtDlpLine::Filepath(path)) => {
                self.filepath = Some(path);
            }
            Some(YtDlpLine::Download(update)) => {
                if let Some(downloaded) = update.downloaded {
                    self.progress.done_bytes = downloaded;
                }
                if let Some(total) = update.total {
                    self.progress.total_bytes = Some(total);
                }
                self.progress.speed_bps = update.speed;
                self.progress.eta_secs = update.eta;
                self.ensure_stage("download");
                let _ = self
                    .events
                    .send(EngineEvent::Progress(self.progress.clone()));
                if update.finished {
                    self.progress.speed_bps = None;
                    self.progress.eta_secs = None;
                }
            }
            Some(YtDlpLine::Postprocess { processor, status }) => {
                let stage = stage_for_postprocessor(&processor);
                if status.eq_ignore_ascii_case("started") {
                    self.set_stage(&stage);
                } else {
                    self.ensure_stage(&stage);
                }
            }
            None => {}
        }
    }

    fn set_stage(&mut self, stage: &str) {
        self.progress.stage = Some(stage.to_string());
        self.last_stage = Some(stage.to_string());
        let _ = self.events.send(EngineEvent::Stage(stage.to_string()));
        let _ = self
            .events
            .send(EngineEvent::Progress(self.progress.clone()));
    }

    fn ensure_stage(&mut self, stage: &str) {
        if self.last_stage.as_deref() != Some(stage) {
            self.progress.stage = Some(stage.to_string());
            self.last_stage = Some(stage.to_string());
        }
    }
}

fn stage_for_postprocessor(processor: &str) -> String {
    let lower = processor.to_ascii_lowercase();
    if lower.contains("merge") {
        "merge".into()
    } else if lower.contains("extractaudio") || lower.contains("audio") {
        "audio".into()
    } else {
        "processing".into()
    }
}

/// Parses `yt-dlp -J` output into [`MediaInfo`].
pub fn parse_probe_json(json: &str) -> Result<MediaInfo, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|err| format!("invalid metadata JSON: {err}"))?;
    let mut info = MediaInfo {
        title: value
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        thumbnail: value
            .get("thumbnail")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        duration_secs: value
            .get("duration")
            .and_then(|v| v.as_f64())
            .map(|v| v.max(0.0) as u64),
        uploader: value
            .get("uploader")
            .or_else(|| value.get("channel"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        formats: Vec::new(),
    };
    if let Some(formats) = value.get("formats").and_then(|v| v.as_array()) {
        for format in formats {
            let Some(id) = format.get("format_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let height = format
                .get("height")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let ext = format
                .get("ext")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let mut label = id.to_string();
            if let Some(height) = height {
                label.push_str(&format!(" {height}p"));
            }
            if let Some(ext) = &ext {
                label.push_str(&format!(" ({ext})"));
            }
            info.formats.push(FormatInfo {
                id: id.to_string(),
                label,
                height,
                ext,
            });
        }
    }
    Ok(info)
}

/// Maps a failed tool run to an error code without leaking tokens in URLs.
pub fn classify_tool_failure(stderr: &str, exit_code: Option<i32>) -> TaskError {
    let lower = stderr.to_ascii_lowercase();
    let code = if (lower.contains("ffmpeg") || lower.contains("ffprobe"))
        && (lower.contains("not found")
            || lower.contains("not installed")
            || lower.contains("is not recognized")
            || lower.contains("no such file"))
    {
        ErrorCode::ToolMissing
    } else if lower.contains("unsupported url") {
        ErrorCode::Unsupported
    } else if lower.contains("403")
        || lower.contains("401")
        || lower.contains("forbidden")
        || lower.contains("login")
        || lower.contains("sign in")
        || lower.contains("private")
        || lower.contains("members-only")
    {
        ErrorCode::SiteRefused
    } else if lower.contains("404")
        || lower.contains("unavailable")
        || lower.contains("not found")
        || lower.contains("removed")
        || lower.contains("does not exist")
        || lower.contains("no video")
    {
        ErrorCode::Unsupported
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("network")
        || lower.contains("connection")
        || lower.contains("temporary failure")
        || lower.contains("name resolution")
        || lower.contains("ssl")
        || lower.contains("http error 5")
    {
        ErrorCode::Network
    } else {
        ErrorCode::ProcessFailed
    };

    match last_stderr_line(stderr, exit_code) {
        Some(details) => TaskError::new(code, details),
        None => TaskError::code(code),
    }
}

fn last_stderr_line(stderr: &str, exit_code: Option<i32>) -> Option<String> {
    let line = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("ERROR:"))
        .or_else(|| stderr.lines().map(str::trim).rfind(|line| !line.is_empty()))?;
    let redacted = redact_urls(line);
    Some(
        truncate_chars(&redacted, MAX_DETAIL_CHARS).unwrap_or_else(|| match exit_code {
            Some(code) => format!("exit code {code}"),
            None => "process failed".into(),
        }),
    )
}

/// Replaces anything that looks like a URL so query tokens never get stored
/// in task errors or logs.
pub fn redact_urls(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                "[link]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_chars(text: &str, limit: usize) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= limit {
        return Some(text.to_string());
    }
    let mut result: String = text.chars().take(limit).collect();
    result.push('…');
    Some(result)
}

/// Convenience wrapper used by other tool-based engines.
pub fn failed_outcome_error(outcome: &ProcessOutcome) -> TaskError {
    classify_tool_failure(&outcome.stderr_tail.join("\n"), outcome.exit_code())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_places_url_last_and_adds_security_flags() {
        let options = Options {
            quality: Some("1080p".into()),
            subtitles: true,
            ..Default::default()
        };
        let args = build_args(
            "https://example.com/watch?v=1",
            &options,
            Path::new("/out"),
            Path::new("/tmp/ytdlp-1"),
            500,
        );
        let dash = args.iter().position(|a| a == "--").expect("-- separator");
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.com/watch?v=1")
        );
        assert_eq!(dash + 2, args.len());
        assert!(args.contains(&"--no-playlist".to_string()));
        assert!(args.contains(&"-f".to_string()));
        assert!(
            args.iter()
                .any(|a| a == &format_selector(Some(1080)) && a.contains("[height<=?1080]"))
        );
        assert!(
            args.iter()
                .any(|a| a.contains("avc1") && a.contains("mp4a") && a.contains("ext=mp4"))
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--write-subs" && w[1] == "--sub-langs")
        );
        assert!(args.windows(2).any(|w| w[0] == "-r" && w[1] == "500K"));
        assert!(args.windows(2).any(|w| w[0] == "-P" && w[1] == "home:/out"));
        assert!(
            args.iter()
                .any(|a| a.contains("%(progress.downloaded_bytes)s"))
        );
        assert!(args.iter().any(|a| a.starts_with("before_dl:JALB:T|")));
        assert!(args.iter().any(|a| a.starts_with("after_move:JALB:F|")));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--encoding" && w[1] == "utf-8")
        );
    }

    #[test]
    fn format_selector_prefers_mp4_without_quality_limit() {
        let selector = format_selector(None);
        assert!(selector.starts_with("bv*[vcodec^=avc1]+ba[acodec^=mp4a]/"));
        assert!(selector.contains("/b[ext=mp4]/"));
        assert!(!selector.contains("height"));
        let limited = format_selector(Some(720));
        assert!(limited.contains("bv*[vcodec^=avc1][height<=?720]+ba[acodec^=mp4a]/"));
        assert!(limited.ends_with("bv*[height<=?720]+ba/b[height<=?720]"));
    }

    #[test]
    fn build_args_audio_and_playlist_options() {
        let options = Options {
            audio_only: true,
            playlist: true,
            quality: Some("audio".into()),
            ..Default::default()
        };
        let args = build_args(
            "https://example.com/list",
            &options,
            Path::new("o"),
            Path::new("t"),
            0,
        );
        assert!(args.contains(&"-x".to_string()));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--audio-format" && w[1] == "mp3")
        );
        assert!(!args.contains(&"--no-playlist".to_string()));
        assert!(!args.contains(&"-f".to_string()));
        assert!(!args.contains(&"-r".to_string()));
    }

    #[test]
    fn parses_protocol_lines() {
        assert_eq!(
            parse_line("JALB:T|My video | part"),
            Some(YtDlpLine::Title("My video | part".into()))
        );
        assert_eq!(
            parse_line("JALB:F|/out/video.webm"),
            Some(YtDlpLine::Filepath(PathBuf::from("/out/video.webm")))
        );
        let parsed = parse_line("JALB:P|100|NA|1000|2048.5|NA|downloading").expect("progress");
        assert_eq!(
            parsed,
            YtDlpLine::Download(DownloadProgress {
                downloaded: Some(100),
                total: Some(1000),
                speed: Some(2048.5),
                eta: None,
                finished: false,
            })
        );
        let finished = parse_line("JALB:P|1000|1000|NA|NA|0|finished").expect("finished");
        assert!(matches!(finished, YtDlpLine::Download(p) if p.finished));
        let post = parse_line("JALB:POST|Merger|started").expect("post");
        assert_eq!(
            post,
            YtDlpLine::Postprocess {
                processor: "Merger".into(),
                status: "started".into()
            }
        );
        assert_eq!(parse_line("[download] Destination: x"), None);
        assert_eq!(parse_line("JALB:P|bad"), None);
    }

    #[test]
    fn output_parser_tracks_state_and_events() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut parser = OutputParser::new(&tx);
        parser.handle_line("JALB:T|Example");
        parser.handle_line("JALB:P|50|NA|100|10|5|downloading");
        parser.handle_line("JALB:POST|Merger|started");
        parser.handle_line("JALB:POST|Merger|finished");
        parser.handle_line("JALB:F|/out/example.mp4");
        assert_eq!(parser.title.as_deref(), Some("Example"));
        assert_eq!(parser.filepath, Some(PathBuf::from("/out/example.mp4")));

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(events.contains(&EngineEvent::Title("Example".into())));
        assert!(events.contains(&EngineEvent::Stage("merge".into())));
        let last_progress = events
            .iter()
            .rev()
            .find_map(|e| match e {
                EngineEvent::Progress(p) => Some(p),
                _ => None,
            })
            .expect("progress");
        assert_eq!(last_progress.done_bytes, 50);
        assert_eq!(last_progress.total_bytes, Some(100));
        assert_eq!(last_progress.stage.as_deref(), Some("merge"));
    }

    #[test]
    fn parses_probe_json() {
        let json = r#"{
            "title": "Demo",
            "duration": 61.5,
            "uploader": "Someone",
            "thumbnail": "https://img.example/t.jpg",
            "formats": [
                {"format_id": "18", "height": 360, "ext": "mp4"},
                {"format_id": "137", "height": 1080, "ext": "mp4"},
                {"bad": true}
            ]
        }"#;
        let info = parse_probe_json(json).expect("parse");
        assert_eq!(info.title.as_deref(), Some("Demo"));
        assert_eq!(info.duration_secs, Some(61));
        assert_eq!(info.uploader.as_deref(), Some("Someone"));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[1].height, Some(1080));
        assert!(info.formats[1].label.contains("1080p"));
        assert!(parse_probe_json("not json").is_err());
    }

    #[test]
    fn classifies_tool_failures_and_redacts_links() {
        let err = classify_tool_failure(
            "ERROR: HTTP Error 403: Forbidden https://x.test/v?id=secret",
            Some(1),
        );
        assert_eq!(err.code, ErrorCode::SiteRefused);
        let details = err.details.expect("details");
        assert!(!details.contains("secret"));
        assert!(details.contains("[link]"));

        assert_eq!(
            classify_tool_failure("ERROR: Unsupported URL: https://x", Some(1)).code,
            ErrorCode::Unsupported
        );
        assert_eq!(
            classify_tool_failure("ERROR: Video unavailable", Some(1)).code,
            ErrorCode::Unsupported
        );
        assert_eq!(
            classify_tool_failure("ERROR: unable to download page: timed out", Some(1)).code,
            ErrorCode::Network
        );
        assert_eq!(
            classify_tool_failure("ERROR: ffmpeg is not installed", Some(1)).code,
            ErrorCode::ToolMissing
        );
        assert_eq!(
            classify_tool_failure("something odd happened", Some(2)).code,
            ErrorCode::ProcessFailed
        );
        let long = classify_tool_failure(&"x".repeat(500), Some(1));
        assert!(long.details.expect("details").chars().count() <= MAX_DETAIL_CHARS + 1);
    }

    #[test]
    fn probe_args_end_with_separator_and_url() {
        let args = build_probe_args("https://example.com/v");
        assert_eq!(
            args,
            vec![
                "-J",
                "--encoding",
                "utf-8",
                "--no-warnings",
                "--no-playlist",
                "--",
                "https://example.com/v"
            ]
        );
    }
}
