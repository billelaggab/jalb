//! Direct HTTP/HTTPS file engine with `.part` files, resume support, parallel
//! segmented downloads and optional speed limiting.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, IF_RANGE,
    LAST_MODIFIED, RANGE,
};
use reqwest::{Client, Response, StatusCode};
use sanitize_filename::sanitize_with_options;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::core::state::{EngineKind, ErrorCode, MediaInfo, Task, TaskError, parse_http_url};
use crate::engines::{Engine, EngineEvent, SpeedLimit};
use crate::storage::config::default_download_dir;

/// Longest file name, in characters, that Jalb writes.
const MAX_FILENAME_CHARS: usize = 120;
/// Longest extension kept when shortening a name.
const MAX_EXT_CHARS: usize = 10;
/// Minimum interval between progress events.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// Smallest file downloaded in parallel segments.
const SEGMENT_MIN_BYTES: u64 = 4 * 1024 * 1024;
/// Most parallel segment connections used for one HTTP download.
const MAX_SEGMENTS: u64 = 4;
/// Interval between saved segment positions.
const META_SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// Engine for direct file downloads over HTTP(S).
pub struct HttpEngine {
    client: Client,
    speed: SpeedLimit,
    /// Partial files of tasks that currently have one on disk.
    partials: Mutex<HashMap<i64, (PathBuf, PathBuf)>>,
}

impl HttpEngine {
    pub fn new(_temp_root: &Path) -> Self {
        let client = match Client::builder()
            .user_agent(format!("Jalb/{}", env!("CARGO_PKG_VERSION")))
            .build()
        {
            Ok(client) => client,
            Err(_) => Client::new(),
        };
        Self {
            client,
            speed: SpeedLimit::default(),
            partials: Mutex::new(HashMap::new()),
        }
    }

    fn remember_partial(&self, task_id: i64, part: PathBuf, meta: PathBuf) {
        if let Ok(mut map) = self.partials.lock() {
            map.insert(task_id, (part, meta));
        }
    }

    fn forget_partial(&self, task_id: i64) {
        if let Ok(mut map) = self.partials.lock() {
            map.remove(&task_id);
        }
    }

    /// Runs one download pass. With `allow_parallel`, large responses that have
    /// a validator may be split into segments; otherwise a single stream is
    /// used.
    async fn run_download(
        &self,
        task: &Task,
        url: &Url,
        output_dir: &Path,
        events: &mpsc::UnboundedSender<EngineEvent>,
        cancel: &CancellationToken,
        allow_parallel: bool,
    ) -> Result<RunOutcome, TaskError> {
        let opened = open_download(&self.client, url, output_dir, cancel, allow_parallel).await?;

        let (mut response, final_path, part_path, meta_path, mut done, append, mut total, meta) =
            match opened {
                Opened::Complete {
                    final_path,
                    part_path,
                    meta_path,
                    total,
                } => {
                    finalize_complete(&final_path, &part_path, &meta_path).await?;
                    emit_final(events, total.unwrap_or_default(), total);
                    return Ok(RunOutcome::Done(final_path));
                }
                Opened::Segmented(plan) => {
                    self.remember_partial(task.id, plan.part_path.clone(), plan.meta_path.clone());
                    if let Err(err) = ensure_part_length(&plan.part_path, plan.total).await {
                        self.forget_partial(task.id);
                        return Err(err);
                    }
                    if let Err(err) = write_meta(&plan.meta_path, &plan.meta).await {
                        self.forget_partial(task.id);
                        return Err(err);
                    }
                    let limit_bps = f64::from(self.speed.get()) * 1024.0;
                    let final_path = plan.final_path.clone();
                    let part_path = plan.part_path.clone();
                    let meta_path = plan.meta_path.clone();
                    let total = plan.total;
                    match download_segmented(&self.client, url, plan, events, cancel, limit_bps)
                        .await?
                    {
                        SegmentedOutcome::Done => {
                            let final_path = match rename_part(&part_path, &final_path).await {
                                Ok(path) => path,
                                Err(err) => return Err(err),
                            };
                            let _ = tokio::fs::remove_file(&meta_path).await;
                            self.forget_partial(task.id);
                            emit_final(events, total, Some(total));
                            return Ok(RunOutcome::Done(final_path));
                        }
                        SegmentedOutcome::Restart => {
                            let _ = tokio::fs::remove_file(&part_path).await;
                            let _ = tokio::fs::remove_file(&meta_path).await;
                            self.forget_partial(task.id);
                            return Ok(RunOutcome::Restart);
                        }
                    }
                }
                Opened::Download {
                    response,
                    final_path,
                    part_path,
                    meta_path,
                    done,
                    append,
                    total,
                    meta,
                } => (
                    response, final_path, part_path, meta_path, done, append, total, meta,
                ),
            };

        self.remember_partial(task.id, part_path.clone(), meta_path.clone());
        if let Err(err) = write_meta(&meta_path, &meta).await {
            self.forget_partial(task.id);
            return Err(err);
        }

        let mut file = if append {
            tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&part_path)
                .await
        } else {
            tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_path)
                .await
        }
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("open partial file: {err}")))?;

        let started = Instant::now();
        let mut last_emit_time = started;
        let mut last_emit_done = done;
        let mut speed_ewma: Option<f64> = None;
        emit_progress(events, done, total, None, Some("download"));

        let limit_bps = f64::from(self.speed.get()) * 1024.0;
        let mut throttle_start = Instant::now();
        let mut throttled_bytes = 0u64;

        let result: Result<(), TaskError> = async {
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = file.flush().await;
                        return Err(TaskError::code(ErrorCode::Cancelled));
                    }
                    chunk = response.chunk() => chunk,
                };
                match chunk {
                    Ok(Some(bytes)) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if let Err(err) = file.write_all(&bytes).await {
                            let _ = file.flush().await;
                            return Err(TaskError::new(
                                ErrorCode::Io,
                                format!("write failed: {err}"),
                            ));
                        }
                        done = done.saturating_add(bytes.len() as u64);

                        if limit_bps > 0.0 {
                            throttled_bytes = throttled_bytes.saturating_add(bytes.len() as u64);
                            let expected =
                                Duration::from_secs_f64(throttled_bytes as f64 / limit_bps);
                            let elapsed = throttle_start.elapsed();
                            if expected > elapsed {
                                let wait = expected - elapsed;
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        let _ = file.flush().await;
                                        return Err(TaskError::code(ErrorCode::Cancelled));
                                    }
                                    _ = tokio::time::sleep(wait) => {}
                                }
                            } else {
                                throttle_start = Instant::now();
                                throttled_bytes = 0;
                            }
                        }

                        let now = Instant::now();
                        if now.duration_since(last_emit_time) >= PROGRESS_INTERVAL {
                            let dt = now.duration_since(last_emit_time).as_secs_f64();
                            let speed = if dt > 0.0 {
                                let instant = (done.saturating_sub(last_emit_done)) as f64 / dt;
                                let smoothed = match speed_ewma {
                                    Some(prev) => 0.4 * instant + 0.6 * prev,
                                    None => instant,
                                };
                                speed_ewma = Some(smoothed);
                                Some(smoothed)
                            } else {
                                speed_ewma
                            };
                            last_emit_time = now;
                            last_emit_done = done;
                            emit_progress(events, done, total, speed, Some("download"));
                        }
                    }
                    Ok(None) => {
                        if let Some(expected_total) = total
                            && done < expected_total
                        {
                            let _ = file.flush().await;
                            return Err(TaskError::new(
                                ErrorCode::Network,
                                "connection closed before the download finished",
                            ));
                        }
                        break;
                    }
                    Err(_) => {
                        let _ = file.flush().await;
                        return Err(TaskError::new(
                            ErrorCode::Network,
                            "connection dropped while downloading",
                        ));
                    }
                }
            }
            if let Err(err) = file.flush().await {
                return Err(TaskError::new(
                    ErrorCode::Io,
                    format!("flush failed: {err}"),
                ));
            }
            Ok(())
        }
        .await;

        // Keep the partial file and its metadata on failure so the task can
        // resume or be cleaned up later.
        result?;
        drop(file);

        let final_path = rename_part(&part_path, &final_path).await?;
        let _ = tokio::fs::remove_file(&meta_path).await;
        self.forget_partial(task.id);
        if total.is_none() {
            total = Some(done);
        }
        emit_final(events, done, total);
        Ok(RunOutcome::Done(final_path))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PartialMeta {
    etag: Option<String>,
    last_modified: Option<String>,
    total_bytes: Option<u64>,
    /// Segment positions for a parallel download; `None` for a single stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segments: Option<Vec<SegmentState>>,
}

/// One byte range `[start, end)` of a parallel download and how far it got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SegmentState {
    start: u64,
    end: u64,
    next: u64,
}

impl SegmentState {
    fn is_complete(&self) -> bool {
        self.next >= self.end
    }

    fn done(&self) -> u64 {
        self.next.saturating_sub(self.start)
    }
}

/// Splits `total` bytes into at most `count` contiguous, non-empty ranges.
fn plan_segments(total: u64, count: u64) -> Vec<SegmentState> {
    if total == 0 || count == 0 {
        return Vec::new();
    }
    let count = count.min(total);
    let base = total / count;
    let rem = total % count;
    let mut segments = Vec::with_capacity(count as usize);
    let mut start = 0u64;
    for index in 0..count {
        let len = base + u64::from(index < rem);
        let end = start + len;
        segments.push(SegmentState {
            start,
            end,
            next: start,
        });
        start = end;
    }
    segments
}

/// Checks that `segments` contiguously cover `[0, total)` and that every
/// position is inside its range.
fn valid_segments(segments: &[SegmentState], total: u64) -> bool {
    if total == 0 || segments.is_empty() || segments.len() as u64 > MAX_SEGMENTS {
        return false;
    }
    let mut expected = 0u64;
    for segment in segments {
        if segment.start != expected
            || segment.end <= segment.start
            || segment.next < segment.start
            || segment.next > segment.end
        {
            return false;
        }
        expected = segment.end;
    }
    expected == total
}

/// Returns usable segments from metadata when the preallocated partial file
/// still matches the recorded total size.
fn resumable_segments(meta: &PartialMeta, part_len: u64) -> Option<Vec<SegmentState>> {
    let total = meta.total_bytes?;
    if total == 0 || total != part_len {
        return None;
    }
    let segments = meta.segments.as_ref()?;
    if !valid_segments(segments, total) {
        return None;
    }
    Some(segments.clone())
}

/// Only `Accept-Ranges: bytes` (or an absent header) allows parallel requests.
fn accepts_ranges(headers: &HeaderMap) -> bool {
    match headers.get(ACCEPT_RANGES) {
        None => true,
        Some(value) => value
            .to_str()
            .map(|value| value.to_ascii_lowercase().contains("bytes"))
            .unwrap_or(false),
    }
}

/// Plans a parallel download for a fresh response, when the size and a strong
/// validator are known and the file is large enough.
fn fresh_segments(
    headers: &HeaderMap,
    total: Option<u64>,
    meta: &PartialMeta,
    allow_parallel: bool,
) -> Option<(u64, Vec<SegmentState>)> {
    if !allow_parallel {
        return None;
    }
    let total = total?;
    if total < SEGMENT_MIN_BYTES || meta.validator().is_none() || !accepts_ranges(headers) {
        return None;
    }
    let segments = plan_segments(total, MAX_SEGMENTS);
    if segments.len() < 2 {
        return None;
    }
    Some((total, segments))
}

fn meta_with_segments(meta: &PartialMeta, total: u64, segments: Vec<SegmentState>) -> PartialMeta {
    PartialMeta {
        etag: meta.etag.clone(),
        last_modified: meta.last_modified.clone(),
        total_bytes: Some(total),
        segments: Some(segments),
    }
}

fn snapshot_segments(shared: &Mutex<Vec<SegmentState>>) -> Vec<SegmentState> {
    shared.lock().map(|guard| guard.clone()).unwrap_or_default()
}

/// Result of a segmented download attempt.
enum SegmentedOutcome {
    Done,
    /// The server ignored the range, changed the file or returned an unexpected
    /// range; the caller restarts as a single stream from scratch.
    Restart,
}

/// Outcome of one download pass; `Restart` asks for a fresh single-stream pass.
enum RunOutcome {
    Done(PathBuf),
    Restart,
}

/// A parsed parallel download request.
struct SegmentedDownload {
    final_path: PathBuf,
    part_path: PathBuf,
    meta_path: PathBuf,
    total: u64,
    meta: PartialMeta,
    segments: Vec<SegmentState>,
}

impl PartialMeta {
    /// A strong ETag or Last-Modified value that can be used with `If-Range`.
    fn validator(&self) -> Option<&str> {
        if let Some(etag) = &self.etag {
            let trimmed = etag.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("W/") && !trimmed.starts_with("w/") {
                return Some(trimmed);
            }
        }
        self.last_modified
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

enum Opened {
    Download {
        response: Response,
        final_path: PathBuf,
        part_path: PathBuf,
        meta_path: PathBuf,
        done: u64,
        append: bool,
        total: Option<u64>,
        meta: PartialMeta,
    },
    Complete {
        final_path: PathBuf,
        part_path: PathBuf,
        meta_path: PathBuf,
        total: Option<u64>,
    },
    Segmented(SegmentedDownload),
}

#[async_trait]
impl Engine for HttpEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Http
    }

    fn set_speed_limit(&self, kbps: u32) {
        self.speed.set(kbps);
    }

    async fn probe(&self, url: &Url, cancel: &CancellationToken) -> Result<MediaInfo, TaskError> {
        let response = match send_get(&self.client, url, None, cancel).await {
            Ok(response) => response,
            Err(err) => return Err(err),
        };
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        let headers = response.headers();
        let title = filename_from_content_disposition(
            headers
                .get(CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or(""),
        )
        .or_else(|| filename_from_url(url));
        Ok(MediaInfo {
            title,
            ..Default::default()
        })
    }

    async fn download(
        &self,
        task: &Task,
        events: mpsc::UnboundedSender<EngineEvent>,
        cancel: CancellationToken,
    ) -> Result<PathBuf, TaskError> {
        let url = parse_http_url(&task.url)?;
        let output_dir = task
            .options
            .output_dir
            .clone()
            .unwrap_or_else(default_download_dir);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("create output folder: {err}")))?;

        match self
            .run_download(task, &url, &output_dir, &events, &cancel, true)
            .await?
        {
            RunOutcome::Done(path) => Ok(path),
            RunOutcome::Restart => match self
                .run_download(task, &url, &output_dir, &events, &cancel, false)
                .await?
            {
                RunOutcome::Done(path) => Ok(path),
                RunOutcome::Restart => Err(TaskError::new(
                    ErrorCode::ProcessFailed,
                    "server ignored range requests",
                )),
            },
        }
    }

    async fn cleanup_partials(&self, task: &Task) {
        let entry = self
            .partials
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&task.id));
        if let Some((part, meta)) = entry {
            let _ = tokio::fs::remove_file(part).await;
            let _ = tokio::fs::remove_file(meta).await;
        }
    }
}

async fn open_download(
    client: &Client,
    url: &Url,
    output_dir: &Path,
    cancel: &CancellationToken,
    allow_parallel: bool,
) -> Result<Opened, TaskError> {
    let first = send_get(client, url, None, cancel).await?;
    let status = first.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Err(TaskError::new(
            ErrorCode::ProcessFailed,
            "server rejected the initial request",
        ));
    }
    if !status.is_success() {
        return Err(status_error(status));
    }

    let headers = first.headers();
    let content_disposition = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let raw_name = filename_from_content_disposition(content_disposition)
        .or_else(|| filename_from_url(url))
        .unwrap_or_else(|| fallback_name(content_type));
    let filename = sanitize_filename(&raw_name);
    let final_path = unique_path(output_dir, &filename);
    let part_path = with_suffix(&final_path, ".part");
    let meta_path = with_suffix(&final_path, ".part.meta");

    let meta_from = |headers: &HeaderMap, fallback: &PartialMeta| PartialMeta {
        etag: headers
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .or_else(|| fallback.etag.clone()),
        last_modified: headers
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .or_else(|| fallback.last_modified.clone()),
        total_bytes: fallback.total_bytes,
        segments: None,
    };

    let existing_len = file_len(&part_path).await;
    let meta = read_meta(&meta_path).await.unwrap_or_default();
    let validator = meta.validator().map(str::to_string);
    let current = PartialMeta {
        etag: headers
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        last_modified: headers
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        total_bytes: first.content_length(),
        segments: None,
    };
    // A partial file can only resume when the server still reports the same
    // size and validator for the resource.
    let same_resource = existing_len > 0
        && current.total_bytes.is_some()
        && current.total_bytes == meta.total_bytes
        && current.validator().is_some()
        && current.validator() == meta.validator();

    if existing_len > 0
        && let Some(validator) = validator
    {
        if !same_resource {
            let _ = tokio::fs::remove_file(&part_path).await;
            let _ = tokio::fs::remove_file(&meta_path).await;
            return fresh_download(
                first,
                final_path,
                part_path,
                meta_path,
                &meta_from,
                allow_parallel,
            )
            .await;
        }
        if meta.segments.is_some() {
            let Some(segments) = resumable_segments(&meta, existing_len) else {
                let _ = tokio::fs::remove_file(&part_path).await;
                let _ = tokio::fs::remove_file(&meta_path).await;
                return fresh_download(
                    first,
                    final_path,
                    part_path,
                    meta_path,
                    &meta_from,
                    allow_parallel,
                )
                .await;
            };
            drop(first);
            if segments.iter().all(SegmentState::is_complete) {
                return Ok(Opened::Complete {
                    final_path,
                    part_path,
                    meta_path,
                    total: Some(existing_len),
                });
            }
            let mut updated = current;
            updated.total_bytes = Some(existing_len);
            updated.segments = Some(segments.clone());
            return Ok(Opened::Segmented(SegmentedDownload {
                final_path,
                part_path,
                meta_path,
                total: existing_len,
                meta: updated,
                segments,
            }));
        }
        drop(first);
        let ranged = send_get(client, url, Some((existing_len, &validator)), cancel).await?;
        let status = ranged.status();
        if status == StatusCode::PARTIAL_CONTENT {
            let headers = ranged.headers();
            let range = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range);
            let start_ok = range
                .map(|(start, _)| start == existing_len)
                .unwrap_or(false);
            if start_ok {
                let range_total = range.and_then(|(_, total)| total);
                let total = range_total
                    .or(meta.total_bytes)
                    .or_else(|| ranged.content_length().map(|len| existing_len + len));
                let mut updated = meta_from(headers, &meta);
                updated.total_bytes = total;
                return Ok(Opened::Download {
                    response: ranged,
                    final_path,
                    part_path,
                    meta_path,
                    done: existing_len,
                    append: true,
                    total,
                    meta: updated,
                });
            }
            drop(ranged);
            let _ = tokio::fs::remove_file(&part_path).await;
            let _ = tokio::fs::remove_file(&meta_path).await;
            let fresh = send_get(client, url, None, cancel).await?;
            return fresh_download(
                fresh,
                final_path,
                part_path,
                meta_path,
                &meta_from,
                allow_parallel,
            )
            .await;
        }
        if status == StatusCode::OK {
            // The server ignored `Range`; restart from the beginning.
            let headers = ranged.headers();
            let total = ranged.content_length();
            let mut updated = meta_from(headers, &PartialMeta::default());
            updated.total_bytes = total;
            return Ok(Opened::Download {
                response: ranged,
                final_path,
                part_path,
                meta_path,
                done: 0,
                append: false,
                total,
                meta: updated,
            });
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            drop(ranged);
            if meta.total_bytes == Some(existing_len) && existing_len > 0 {
                return Ok(Opened::Complete {
                    final_path,
                    part_path,
                    meta_path,
                    total: Some(existing_len),
                });
            }
            let _ = tokio::fs::remove_file(&part_path).await;
            let _ = tokio::fs::remove_file(&meta_path).await;
            let fresh = send_get(client, url, None, cancel).await?;
            return fresh_download(
                fresh,
                final_path,
                part_path,
                meta_path,
                &meta_from,
                allow_parallel,
            )
            .await;
        }
        return Err(status_error(status));
    }

    // No usable partial: start from scratch.
    fresh_download(
        first,
        final_path,
        part_path,
        meta_path,
        &meta_from,
        allow_parallel,
    )
    .await
}

async fn fresh_download(
    response: Response,
    final_path: PathBuf,
    part_path: PathBuf,
    meta_path: PathBuf,
    meta_from: &impl Fn(&HeaderMap, &PartialMeta) -> PartialMeta,
    allow_parallel: bool,
) -> Result<Opened, TaskError> {
    let status = response.status();
    if !status.is_success() {
        return Err(status_error(status));
    }
    let headers = response.headers();
    let total = response.content_length();
    let mut updated = meta_from(headers, &PartialMeta::default());
    updated.total_bytes = total;
    if let Some((total, segments)) = fresh_segments(headers, total, &updated, allow_parallel) {
        updated.segments = Some(segments.clone());
        drop(response);
        return Ok(Opened::Segmented(SegmentedDownload {
            final_path,
            part_path,
            meta_path,
            total,
            meta: updated,
            segments,
        }));
    }
    Ok(Opened::Download {
        response,
        final_path,
        part_path,
        meta_path,
        done: 0,
        append: false,
        total,
        meta: updated,
    })
}

async fn send_get(
    client: &Client,
    url: &Url,
    range: Option<(u64, &str)>,
    cancel: &CancellationToken,
) -> Result<Response, TaskError> {
    let mut request = client.get(url.clone());
    if let Some((start, validator)) = range {
        request = request
            .header(RANGE, format!("bytes={start}-"))
            .header(IF_RANGE, validator);
    }
    let send = request.send();
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(TaskError::code(ErrorCode::Cancelled)),
        result = &mut send => result.map_err(|err| {
            let detail = if err.is_timeout() {
                "request timed out"
            } else if err.is_connect() {
                "could not connect to the server"
            } else {
                "request failed"
            };
            TaskError::new(ErrorCode::Network, detail)
        }),
    }
}

fn status_error(status: StatusCode) -> TaskError {
    let detail = format!("HTTP {}", status.as_u16());
    let code = match status.as_u16() {
        401 | 403 | 451 => ErrorCode::SiteRefused,
        404 | 410 => ErrorCode::Unsupported,
        408 | 429 | 500..=599 => ErrorCode::Network,
        _ => ErrorCode::ProcessFailed,
    };
    TaskError::new(code, detail)
}

/// Parses `bytes start-end/total` into inclusive start, inclusive end and total.
fn parse_content_range_parts(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = total.trim();
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (start, _end, total) = parse_content_range_parts(value)?;
    Some((start, total))
}

async fn ensure_part_length(path: &Path, total: u64) -> Result<(), TaskError> {
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("open partial file: {err}")))?;
    file.set_len(total)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("resize partial file: {err}")))?;
    Ok(())
}

enum WorkerOutcome {
    Done,
    Restart,
}

enum SegmentFailure {
    Restart,
    Failed(TaskError),
}

/// Everything one segment worker needs to fetch its range.
struct SegmentWorker {
    client: Client,
    url: Url,
    part_path: PathBuf,
    index: usize,
    total: u64,
    validator: String,
    etag: Option<String>,
    last_modified: Option<String>,
    limit_bps: f64,
    shared: Arc<Mutex<Vec<SegmentState>>>,
    stop: CancellationToken,
    cancel: CancellationToken,
}

/// A segment reply must not come from a different version of the resource.
fn response_matches_resource(
    headers: &HeaderMap,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> bool {
    for (name, expected) in [(ETAG, etag), (LAST_MODIFIED, last_modified)] {
        if let (Some(expected), Some(actual)) = (
            expected.map(str::trim),
            headers.get(&name).and_then(|value| value.to_str().ok()),
        ) && actual.trim() != expected
        {
            return false;
        }
    }
    true
}

fn request_error(err: reqwest::Error) -> TaskError {
    let detail = if err.is_timeout() {
        "request timed out"
    } else if err.is_connect() {
        "could not connect to the server"
    } else {
        "request failed"
    };
    TaskError::new(ErrorCode::Network, detail)
}

fn cancelled() -> SegmentFailure {
    SegmentFailure::Failed(TaskError::code(ErrorCode::Cancelled))
}

async fn run_segment(worker: SegmentWorker) -> Result<(), SegmentFailure> {
    let SegmentWorker {
        client,
        url,
        part_path,
        index,
        total,
        validator,
        etag,
        last_modified,
        limit_bps,
        shared,
        stop,
        cancel,
    } = worker;
    let (mut position, end) = {
        let guard = shared.lock().map_err(|_| {
            SegmentFailure::Failed(TaskError::new(
                ErrorCode::ProcessFailed,
                "segment state is unavailable",
            ))
        })?;
        let Some(segment) = guard.get(index).copied() else {
            return Err(SegmentFailure::Failed(TaskError::new(
                ErrorCode::ProcessFailed,
                "segment is missing",
            )));
        };
        (segment.next, segment.end)
    };
    if position >= end {
        return Ok(());
    }

    let request = client
        .get(url)
        .header(RANGE, format!("bytes={position}-{}", end - 1))
        .header(IF_RANGE, validator);
    let send = request.send();
    tokio::pin!(send);
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled()),
        _ = stop.cancelled() => return Err(cancelled()),
        result = &mut send => result.map_err(|err| SegmentFailure::Failed(request_error(err)))?,
    };

    let status = response.status();
    if status == StatusCode::OK || status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Err(SegmentFailure::Restart);
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(SegmentFailure::Failed(status_error(status)));
    }
    let range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range_parts);
    let range_ok = range
        .map(|(start, got_end, got_total)| {
            start == position && got_end == end - 1 && got_total == Some(total)
        })
        .unwrap_or(false);
    if !range_ok
        || !response_matches_resource(
            response.headers(),
            etag.as_deref(),
            last_modified.as_deref(),
        )
    {
        return Err(SegmentFailure::Restart);
    }
    if let Some(len) = response.content_length()
        && len != end - position
    {
        return Err(SegmentFailure::Restart);
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part_path)
        .await
        .map_err(|err| {
            SegmentFailure::Failed(TaskError::new(
                ErrorCode::Io,
                format!("open partial file: {err}"),
            ))
        })?;
    file.seek(SeekFrom::Start(position)).await.map_err(|err| {
        SegmentFailure::Failed(TaskError::new(ErrorCode::Io, format!("seek failed: {err}")))
    })?;

    let mut stream = response.bytes_stream();
    let mut throttle_start = Instant::now();
    let mut throttled_bytes = 0u64;
    while position < end {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = file.flush().await;
                return Err(cancelled());
            }
            _ = stop.cancelled() => {
                let _ = file.flush().await;
                return Err(cancelled());
            }
            chunk = stream.next() => chunk,
        };
        match next {
            Some(Ok(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                let remaining = end - position;
                let take = (chunk.len() as u64).min(remaining) as usize;
                if let Err(err) = file.write_all(&chunk[..take]).await {
                    let _ = file.flush().await;
                    return Err(SegmentFailure::Failed(TaskError::new(
                        ErrorCode::Io,
                        format!("write failed: {err}"),
                    )));
                }
                position += take as u64;
                if let Ok(mut guard) = shared.lock()
                    && let Some(segment) = guard.get_mut(index)
                {
                    segment.next = position;
                }
                if limit_bps > 0.0 {
                    throttled_bytes = throttled_bytes.saturating_add(take as u64);
                    let expected = Duration::from_secs_f64(throttled_bytes as f64 / limit_bps);
                    let elapsed = throttle_start.elapsed();
                    if expected > elapsed {
                        let wait = expected - elapsed;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = file.flush().await;
                                return Err(cancelled());
                            }
                            _ = stop.cancelled() => {
                                let _ = file.flush().await;
                                return Err(cancelled());
                            }
                            _ = tokio::time::sleep(wait) => {}
                        }
                    } else {
                        throttle_start = Instant::now();
                        throttled_bytes = 0;
                    }
                }
                if take < chunk.len() {
                    break;
                }
            }
            Some(Err(_)) => {
                let _ = file.flush().await;
                return Err(SegmentFailure::Failed(TaskError::new(
                    ErrorCode::Network,
                    "connection dropped while downloading",
                )));
            }
            None => break,
        }
    }
    if let Err(err) = file.flush().await {
        return Err(SegmentFailure::Failed(TaskError::new(
            ErrorCode::Io,
            format!("flush failed: {err}"),
        )));
    }
    if position < end {
        return Err(SegmentFailure::Failed(TaskError::new(
            ErrorCode::Network,
            "connection closed before the segment finished",
        )));
    }
    Ok(())
}

async fn persist_segments(
    meta_path: &Path,
    meta: &PartialMeta,
    total: u64,
    shared: &Mutex<Vec<SegmentState>>,
) {
    let segments = snapshot_segments(shared);
    let _ = write_meta(meta_path, &meta_with_segments(meta, total, segments)).await;
}

/// Downloads every segment concurrently, saves segment positions periodically
/// and reports aggregate progress. On cancellation or failure the partial
/// file and segment positions stay on disk so the next attempt can resume.
async fn download_segmented(
    client: &Client,
    url: &Url,
    plan: SegmentedDownload,
    events: &mpsc::UnboundedSender<EngineEvent>,
    cancel: &CancellationToken,
    limit_bps: f64,
) -> Result<SegmentedOutcome, TaskError> {
    let SegmentedDownload {
        final_path: _,
        part_path,
        meta_path,
        total,
        meta,
        segments,
    } = plan;
    let Some(validator) = meta.validator().map(str::to_string) else {
        return Err(TaskError::new(
            ErrorCode::ProcessFailed,
            "missing range validator",
        ));
    };
    let shared = Arc::new(Mutex::new(segments.clone()));
    let workers = segments
        .iter()
        .filter(|segment| !segment.is_complete())
        .count()
        .max(1) as f64;
    let initial_done: u64 = segments.iter().map(SegmentState::done).sum();
    emit_progress(events, initial_done, Some(total), None, Some("download"));

    let stop = CancellationToken::new();
    let mut set: JoinSet<Result<WorkerOutcome, TaskError>> = JoinSet::new();
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_complete() {
            continue;
        }
        let worker = SegmentWorker {
            client: client.clone(),
            url: url.clone(),
            part_path: part_path.clone(),
            index,
            total,
            validator: validator.clone(),
            etag: meta.etag.clone(),
            last_modified: meta.last_modified.clone(),
            limit_bps: limit_bps / workers,
            shared: Arc::clone(&shared),
            stop: stop.clone(),
            cancel: cancel.clone(),
        };
        set.spawn(async move {
            match run_segment(worker).await {
                Ok(()) => Ok(WorkerOutcome::Done),
                Err(SegmentFailure::Restart) => Ok(WorkerOutcome::Restart),
                Err(SegmentFailure::Failed(err)) => Err(err),
            }
        });
    }
    let mut interval = tokio::time::interval(PROGRESS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    let started = Instant::now();
    let mut last_emit_time = started;
    let mut last_emit_done = initial_done;
    let mut speed_ewma: Option<f64> = None;
    let mut last_meta_save = Instant::now();

    while !set.is_empty() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stop.cancel();
                while set.join_next().await.is_some() {}
                persist_segments(&meta_path, &meta, total, &shared).await;
                return Err(TaskError::code(ErrorCode::Cancelled));
            }
            _ = interval.tick() => {
                let snapshot = snapshot_segments(&shared);
                let done: u64 = snapshot.iter().map(SegmentState::done).sum();
                let now = Instant::now();
                let dt = now.duration_since(last_emit_time).as_secs_f64();
                let speed = if dt > 0.0 {
                    let instant = (done.saturating_sub(last_emit_done)) as f64 / dt;
                    let smoothed = match speed_ewma {
                        Some(prev) => 0.4 * instant + 0.6 * prev,
                        None => instant,
                    };
                    speed_ewma = Some(smoothed);
                    Some(smoothed)
                } else {
                    speed_ewma
                };
                last_emit_time = now;
                last_emit_done = done;
                emit_progress(events, done, Some(total), speed, Some("download"));
                if now.duration_since(last_meta_save) >= META_SAVE_INTERVAL {
                    let updated = meta_with_segments(&meta, total, snapshot);
                    let _ = write_meta(&meta_path, &updated).await;
                    last_meta_save = now;
                }
            }
            joined = set.join_next() => {
                match joined {
                    None => break,
                    Some(Ok(Ok(WorkerOutcome::Done))) => {}
                    Some(Ok(Ok(WorkerOutcome::Restart))) => {
                        stop.cancel();
                        while set.join_next().await.is_some() {}
                        return Ok(SegmentedOutcome::Restart);
                    }
                    Some(Ok(Err(err))) => {
                        stop.cancel();
                        while set.join_next().await.is_some() {}
                        persist_segments(&meta_path, &meta, total, &shared).await;
                        return Err(err);
                    }
                    Some(Err(_)) => {
                        stop.cancel();
                        while set.join_next().await.is_some() {}
                        persist_segments(&meta_path, &meta, total, &shared).await;
                        return Err(TaskError::new(ErrorCode::ProcessFailed, "segment task failed"));
                    }
                }
            }
        }
    }

    let snapshot = snapshot_segments(&shared);
    if !snapshot.iter().all(SegmentState::is_complete) {
        persist_segments(&meta_path, &meta, total, &shared).await;
        return Err(TaskError::new(
            ErrorCode::Network,
            "download segments did not finish",
        ));
    }
    Ok(SegmentedOutcome::Done)
}

async fn file_len(path: &Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0)
}

async fn read_meta(path: &Path) -> Option<PartialMeta> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn write_meta(path: &Path, meta: &PartialMeta) -> Result<(), TaskError> {
    let json = serde_json::to_vec(meta).map_err(|err| {
        TaskError::new(ErrorCode::Io, format!("serialize partial metadata: {err}"))
    })?;
    tokio::fs::write(path, json)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("write partial metadata: {err}")))
}

async fn finalize_complete(
    final_path: &Path,
    part_path: &Path,
    meta_path: &Path,
) -> Result<(), TaskError> {
    rename_part(part_path, final_path).await?;
    let _ = tokio::fs::remove_file(meta_path).await;
    Ok(())
}

async fn rename_part(part_path: &Path, final_path: &Path) -> Result<PathBuf, TaskError> {
    match tokio::fs::rename(part_path, final_path).await {
        Ok(()) => Ok(final_path.to_path_buf()),
        Err(err) => {
            // On Windows, renaming over an existing file can fail. Pick a new
            // name instead of overwriting anything.
            if err.kind() == std::io::ErrorKind::AlreadyExists && final_path.exists() {
                let dir = final_path.parent().unwrap_or_else(|| Path::new("."));
                let name = final_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "download".into());
                let new_path = unique_path(dir, &name);
                tokio::fs::rename(part_path, &new_path)
                    .await
                    .map_err(|err| {
                        TaskError::new(ErrorCode::Io, format!("rename failed: {err}"))
                    })?;
                Ok(new_path)
            } else {
                Err(TaskError::new(
                    ErrorCode::Io,
                    format!("rename failed: {err}"),
                ))
            }
        }
    }
}

fn emit_progress(
    events: &mpsc::UnboundedSender<EngineEvent>,
    done: u64,
    total: Option<u64>,
    speed_bps: Option<f64>,
    stage: Option<&str>,
) {
    let eta_secs = total.and_then(|total| {
        let speed = speed_bps?;
        if speed <= 0.0 {
            return None;
        }
        Some(((total.saturating_sub(done)) as f64 / speed) as u64)
    });
    let _ = events.send(EngineEvent::Progress(crate::core::state::Progress {
        done_bytes: done,
        total_bytes: total,
        speed_bps,
        eta_secs,
        stage: stage.map(str::to_string),
        items_done: None,
        items_total: None,
    }));
}

fn emit_final(events: &mpsc::UnboundedSender<EngineEvent>, done: u64, total: Option<u64>) {
    emit_progress(events, done, total.or(Some(done)), None, Some("completed"));
}

/// Returns the filename suggested by a `Content-Disposition` header.
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if let Some(index) = lower.find("filename*=") {
        let rest = &value[index + "filename*=".len()..];
        let raw = rest
            .split(';')
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_matches('"');
        let decoded = if let Some((_charset, encoded)) = raw.split_once("''") {
            percent_decode(encoded)
        } else {
            percent_decode(raw)
        };
        let decoded = decoded.trim().to_string();
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }
    if let Some(index) = lower.find("filename=") {
        let rest = &value[index + "filename=".len()..];
        let raw = rest.split(';').next().unwrap_or(rest).trim();
        let unquoted = raw
            .strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .unwrap_or(raw);
        let unquoted = unquoted.trim();
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

/// Returns the last path segment of a URL, percent-decoded.
pub fn filename_from_url(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    let decoded = percent_decode(segment);
    let decoded = decoded.trim().trim_matches('/').to_string();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Builds a fallback file name from a `Content-Type` value.
pub fn fallback_name(content_type: &str) -> String {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/pdf" => "pdf",
        "application/x-7z-compressed" => "7z",
        "application/x-rar-compressed" | "application/vnd.rar" => "rar",
        "application/x-tar" => "tar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/plain" => "txt",
        "text/html" => "html",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "audio/mpeg" => "mp3",
        "audio/flac" => "flac",
        "audio/wav" | "audio/x-wav" => "wav",
        _ => "bin",
    };
    format!("download.{ext}")
}

/// Makes a header or URL name safe to use as a single file name.
pub fn sanitize_filename(raw: &str) -> String {
    // Keep only the final path component; names are untrusted.
    let last_component = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let trimmed = last_component.trim().trim_matches('.').trim();
    let mut name = if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    };

    name = shorten_name(&name, MAX_FILENAME_CHARS);
    if is_windows_reserved(&name) {
        name.insert(0, '_');
    }
    let sanitized = sanitize_with_options(
        name.as_str(),
        sanitize_filename::Options {
            windows: true,
            truncate: false,
            replacement: "_",
        },
    )
    .into_owned();
    let sanitized = sanitized.trim().to_string();
    let mut result = if sanitized.is_empty() {
        "download".to_string()
    } else {
        sanitized
    };
    if is_windows_reserved(&result) {
        result.insert(0, '_');
    }
    result
}

fn shorten_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_string();
    }
    let (stem, ext) = split_extension(name);
    let ext = if ext.chars().count() <= MAX_EXT_CHARS {
        ext
    } else {
        ""
    };
    let budget = max_chars.saturating_sub(ext.chars().count());
    let stem: String = stem.chars().take(budget).collect();
    let stem = stem.trim_end_matches([' ', '.']);
    if stem.is_empty() {
        return format!(
            "{}{}",
            "download".chars().take(budget).collect::<String>(),
            ext
        );
    }
    format!("{stem}{ext}")
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            let dot_index = name.len() - ext.len() - 1;
            (&name[..dot_index], &name[dot_index..])
        }
        _ => (name, ""),
    }
}

fn is_windows_reserved(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((base.starts_with("COM") || base.starts_with("LPT"))
            && base.len() == 4
            && base.as_bytes()[3].is_ascii_digit())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    path.with_file_name(format!("{name}{suffix}"))
}

/// Picks a path in `dir` that does not exist yet, adding ` (1)`, ` (2)`, ...
pub fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = split_extension(filename);
    for index in 1..10_000u32 {
        let next = dir.join(format!("{stem} ({index}){ext}"));
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}-new{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::{Options, Task};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("jalb-http-test-{}-{label}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\n").into_bytes();
        for (key, value) in headers {
            out.extend_from_slice(format!("{key}: {value}\r\n").as_bytes());
        }
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        out.extend_from_slice(b"Connection: close\r\n\r\n");
        out.extend_from_slice(body);
        out
    }

    fn spawn_server<F>(handler: F) -> (String, std::thread::JoinHandle<()>)
    where
        F: Fn(&str) -> Vec<u8> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            // Serve the first request, then keep serving while the client is
            // active; resume flows open a second connection after dropping
            // the first response.
            let serve = |stream: &mut std::net::TcpStream| {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let bytes = handler(&head);
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            };

            let (mut first, _) = listener.accept().expect("accept");
            serve(&mut first);
            listener.set_nonblocking(true).expect("nonblocking");
            let mut idle_since = std::time::Instant::now();
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        idle_since = std::time::Instant::now();
                        serve(&mut stream);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if idle_since.elapsed() >= Duration::from_millis(300) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// Stops and joins a test server thread.
    struct TestServer {
        stop: std::sync::mpsc::Sender<()>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn join(mut self) {
            self.stop_and_join();
        }

        fn stop_and_join(&mut self) {
            let _ = self.stop.send(());
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    fn read_request_head(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Serves each connection on its own thread so parallel segment requests
    /// can run at the same time.
    fn spawn_concurrent_server<F>(handler: F) -> (String, TestServer)
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let handler = Arc::clone(&handler);
                        workers.push(std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let head = read_request_head(&mut stream);
                            let bytes = handler(&head);
                            let _ = stream.write_all(&bytes);
                            let _ = stream.flush();
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        (
            format!("http://{addr}"),
            TestServer {
                stop: stop_tx,
                handle: Some(handle),
            },
        )
    }

    fn range_in_head(head: &str) -> Option<(u64, u64)> {
        for line in head.lines() {
            let trimmed = line.trim();
            let lower = trimmed.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("range: bytes=") {
                let (start, end) = rest.trim().split_once('-')?;
                return Some((start.parse().ok()?, end.parse().ok()?));
            }
        }
        None
    }

    fn pattern_body(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn task_for(url: &str, dir: &Path) -> Task {
        let mut task = Task::new_queued(
            url.to_string(),
            EngineKind::Http,
            Options {
                output_dir: Some(dir.to_path_buf()),
                ..Default::default()
            },
        );
        task.id = 7;
        task
    }

    #[test]
    fn parses_content_disposition() {
        assert_eq!(
            filename_from_content_disposition("attachment; filename=\"report final.pdf\""),
            Some("report final.pdf".into())
        );
        assert_eq!(
            filename_from_content_disposition("attachment; filename=plain.txt"),
            Some("plain.txt".into())
        );
        assert_eq!(
            filename_from_content_disposition(
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%D9%81%D9%8A%D8%AF%D9%8A%D9%88.mp4"
            ),
            Some("فيديو.mp4".into())
        );
        assert_eq!(filename_from_content_disposition("inline"), None);
    }

    #[test]
    fn file_names_are_sanitized_safely() {
        assert_eq!(sanitize_filename("report final.pdf"), "report final.pdf");
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("a\\b\\c:d*.txt"), "c_d_.txt");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("com1"), "_com1");
        assert_eq!(sanitize_filename("   "), "download");
        assert_eq!(sanitize_filename(".."), "download");
        let arabic = "ملف عربي طويل جدا.mp4";
        assert_eq!(sanitize_filename(arabic), arabic);
        let long = format!("{}.zip", "a".repeat(300));
        let short = sanitize_filename(&long);
        assert!(short.chars().count() <= MAX_FILENAME_CHARS);
        assert!(short.ends_with(".zip"));
        assert_eq!(sanitize_filename("evil/name\u{0000}.txt"), "name.txt");
    }

    #[test]
    fn fallback_names_and_content_range() {
        assert_eq!(
            fallback_name("application/zip; charset=binary"),
            "download.zip"
        );
        assert_eq!(fallback_name("application/octet-stream"), "download.bin");
        assert_eq!(fallback_name("image/jpeg"), "download.jpg");
        assert_eq!(
            parse_content_range("bytes 100-999/1000"),
            Some((100, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 0-9/*"), Some((0, None)));
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn unique_path_adds_counter() {
        let dir = temp_dir("unique");
        std::fs::write(dir.join("file.txt"), b"x").expect("write");
        assert_eq!(unique_path(&dir, "file.txt"), dir.join("file (1).txt"));
        std::fs::write(dir.join("file (1).txt"), b"x").expect("write");
        assert_eq!(unique_path(&dir, "file.txt"), dir.join("file (2).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn downloads_file_with_disposition_name() {
        let dir = temp_dir("basic");
        let (base, server) = spawn_server(|_| {
            response(
                "200 OK",
                &[
                    ("Content-Type", "application/octet-stream"),
                    (
                        "Content-Disposition",
                        "attachment; filename*=\"UTF-8''%D9%81%D9%8A%D8%AF%D9%8A%D9%88.txt\"",
                    ),
                ],
                b"hello world",
            )
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/file"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(path, dir.join("فيديو.txt"));
        assert_eq!(std::fs::read(&path).expect("read"), b"hello world");
        assert!(!with_suffix(&path, ".part").exists());
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resumes_partial_with_range_and_if_range() {
        let dir = temp_dir("resume");
        let final_path = dir.join("big.bin");
        let part_path = with_suffix(&final_path, ".part");
        std::fs::write(&part_path, b"hello ").expect("write partial");
        let meta = PartialMeta {
            etag: Some("\"v1\"".into()),
            last_modified: None,
            total_bytes: Some(11),
            segments: None,
        };
        write_meta(&with_suffix(&final_path, ".part.meta"), &meta)
            .await
            .expect("write meta");

        let (base, server) = spawn_server(|head| {
            let lower = head.to_ascii_lowercase();
            if lower.contains("range: bytes=6-") && lower.contains("if-range: \"v1\"") {
                response(
                    "206 Partial Content",
                    &[("Content-Range", "bytes 6-10/11"), ("ETag", "\"v1\"")],
                    b"world",
                )
            } else {
                response("200 OK", &[("ETag", "\"v1\"")], b"hello world")
            }
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/big.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(path, final_path);
        assert_eq!(std::fs::read(&path).expect("read"), b"hello world");
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restarts_when_server_ignores_range() {
        let dir = temp_dir("ignore-range");
        let final_path = dir.join("data.bin");
        let part_path = with_suffix(&final_path, ".part");
        std::fs::write(&part_path, b"stale").expect("write partial");
        let meta = PartialMeta {
            etag: Some("\"v1\"".into()),
            last_modified: None,
            total_bytes: Some(9),
            segments: None,
        };
        write_meta(&with_suffix(&final_path, ".part.meta"), &meta)
            .await
            .expect("write meta");

        let (base, server) =
            spawn_server(|_| response("200 OK", &[("ETag", "\"v2\"")], b"fresh body"));
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/data.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(std::fs::read(&path).expect("read"), b"fresh body");
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn maps_http_errors_to_codes() {
        for (status_line, code) in [
            ("403 Forbidden", ErrorCode::SiteRefused),
            ("404 Not Found", ErrorCode::Unsupported),
            ("500 Internal Server Error", ErrorCode::Network),
            ("400 Bad Request", ErrorCode::ProcessFailed),
        ] {
            let dir = temp_dir("errors");
            let (base, server) = spawn_server(move |_| response(status_line, &[], b""));
            let engine = HttpEngine::new(&dir);
            let task = task_for(&format!("{base}/file.bin"), &dir);
            let (tx, _rx) = mpsc::unbounded_channel();
            let err = engine
                .download(&task, tx, CancellationToken::new())
                .await
                .expect_err("should fail");
            assert_eq!(err.code, code, "status {status_line}");
            let details = err.details.unwrap_or_default();
            assert!(!details.contains("127.0.0.1"));
            server.join().expect("server");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn cancel_keeps_partial_and_cleanup_removes_it() {
        let dir = temp_dir("cancel");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let head = b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head);
            let _ = stream.write_all(&[b'x'; 1024]);
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(400));
            let _ = stream.write_all(&[b'x'; 1000]);
            let _ = stream.flush();
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("http://{addr}/slow.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let part = with_suffix(&dir.join("slow.bin"), ".part");
        let watched_part = part.clone();
        tokio::spawn(async move {
            // Wait for the first chunk to hit disk so the test exercises
            // keeping an existing partial file rather than an early cancel.
            for _ in 0..200 {
                if watched_part.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let err = engine
            .download(&task, tx, cancel)
            .await
            .expect_err("should cancel");
        assert_eq!(err.code, ErrorCode::Cancelled);
        assert!(part.exists(), "partial file should be kept");
        engine.cleanup_partials(&task).await;
        assert!(!part.exists(), "cleanup should remove the partial file");
        assert!(!with_suffix(&dir.join("slow.bin"), ".part.meta").exists());
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_url_is_rejected_before_network() {
        let dir = temp_dir("invalid");
        let engine = HttpEngine::new(&dir);
        let task = task_for("ftp://example.com/file.bin", &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect_err("invalid url");
        assert_eq!(err.code, ErrorCode::InvalidUrl);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plans_segments_and_validates_saved_positions() {
        let segments = plan_segments(10, 4);
        assert_eq!(segments.len(), 4);
        assert_eq!(
            segments.iter().map(|s| s.start).collect::<Vec<_>>(),
            vec![0, 3, 6, 8]
        );
        assert_eq!(
            segments.iter().map(|s| s.end).collect::<Vec<_>>(),
            vec![3, 6, 8, 10]
        );
        assert!(
            segments
                .iter()
                .all(|s| s.next == s.start && !s.is_complete())
        );
        assert!(valid_segments(&segments, 10));

        let mut broken = segments.clone();
        broken[1].start += 1;
        assert!(!valid_segments(&broken, 10));

        let mut bad_next = segments.clone();
        bad_next[0].next = bad_next[0].end + 1;
        assert!(!valid_segments(&bad_next, 10));

        assert!(plan_segments(0, 4).is_empty());
        assert_eq!(plan_segments(3, 4).len(), 3);

        let meta = PartialMeta {
            etag: Some("\"v1\"".into()),
            last_modified: None,
            total_bytes: Some(10),
            segments: Some(segments.clone()),
        };
        assert!(resumable_segments(&meta, 10).is_some());
        assert!(resumable_segments(&meta, 9).is_none());
        let mut no_segments = meta.clone();
        no_segments.segments = None;
        assert!(resumable_segments(&no_segments, 10).is_none());
    }

    #[test]
    fn plans_parallel_only_for_large_validated_range_responses() {
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT_RANGES,
            reqwest::header::HeaderValue::from_static("bytes"),
        );
        let meta = PartialMeta {
            etag: Some("\"v1\"".into()),
            ..Default::default()
        };
        assert!(fresh_segments(&headers, Some(SEGMENT_MIN_BYTES), &meta, true).is_some());
        assert!(fresh_segments(&headers, Some(SEGMENT_MIN_BYTES - 1), &meta, true).is_none());
        assert!(fresh_segments(&headers, Some(SEGMENT_MIN_BYTES), &meta, false).is_none());
        assert!(fresh_segments(&headers, None, &meta, true).is_none());
        let weak = PartialMeta {
            etag: Some("W/\"v1\"".into()),
            ..Default::default()
        };
        assert!(fresh_segments(&headers, Some(SEGMENT_MIN_BYTES), &weak, true).is_none());
        let no_validator = PartialMeta::default();
        assert!(fresh_segments(&headers, Some(SEGMENT_MIN_BYTES), &no_validator, true).is_none());
        let mut no_ranges = HeaderMap::new();
        no_ranges.insert(
            ACCEPT_RANGES,
            reqwest::header::HeaderValue::from_static("none"),
        );
        assert!(fresh_segments(&no_ranges, Some(SEGMENT_MIN_BYTES), &meta, true).is_none());
        assert!(fresh_segments(&HeaderMap::new(), Some(SEGMENT_MIN_BYTES), &meta, true).is_some());

        let mut etag_headers = HeaderMap::new();
        etag_headers.insert(ETAG, reqwest::header::HeaderValue::from_static("\"v1\""));
        assert!(response_matches_resource(
            &etag_headers,
            Some("\"v1\""),
            Some("Mon, 01 Jan 2024 00:00:00 GMT")
        ));
        assert!(!response_matches_resource(
            &etag_headers,
            Some("\"v2\""),
            None
        ));
    }

    #[tokio::test]
    async fn downloads_large_file_in_parallel_segments() {
        let dir = temp_dir("segmented");
        let body = Arc::new(pattern_body(SEGMENT_MIN_BYTES as usize + 517));
        let ranges: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let data = Arc::clone(&body);
        let recorded = Arc::clone(&ranges);
        let (base, server) = spawn_concurrent_server(move |head| {
            if let Some((start, end)) = range_in_head(head) {
                recorded.lock().expect("lock").push((start, end));
                let slice = &data.as_slice()[start as usize..=end as usize];
                let content_range = format!("bytes {start}-{end}/{}", data.len());
                response(
                    "206 Partial Content",
                    &[
                        ("Content-Range", &content_range),
                        ("ETag", "\"v1\""),
                        ("Accept-Ranges", "bytes"),
                    ],
                    slice,
                )
            } else {
                response(
                    "200 OK",
                    &[
                        ("ETag", "\"v1\""),
                        ("Accept-Ranges", "bytes"),
                        ("Content-Type", "application/octet-stream"),
                    ],
                    data.as_slice(),
                )
            }
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/big.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(path, dir.join("big.bin"));
        assert_eq!(
            std::fs::read(&path).expect("read").as_slice(),
            body.as_slice()
        );
        assert!(!with_suffix(&path, ".part").exists());
        assert!(!with_suffix(&path, ".part.meta").exists());

        let mut requested = ranges.lock().expect("lock").clone();
        requested.sort_unstable();
        let expected: Vec<(u64, u64)> = plan_segments(body.len() as u64, MAX_SEGMENTS)
            .iter()
            .map(|segment| (segment.start, segment.end - 1))
            .collect();
        assert_eq!(requested, expected);
        server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resumes_segmented_download_from_saved_positions() {
        let dir = temp_dir("resume-segmented");
        let total = SEGMENT_MIN_BYTES;
        let body = pattern_body(total as usize);
        let final_path = dir.join("resume.bin");
        let part_path = with_suffix(&final_path, ".part");
        let meta_path = with_suffix(&final_path, ".part.meta");

        let mut segments = plan_segments(total, MAX_SEGMENTS);
        segments[0].next = segments[0].end;
        let resumed = segments[1].start + 123;
        segments[1].next = resumed;

        let mut partial = vec![0u8; total as usize];
        partial[..segments[0].end as usize].copy_from_slice(&body[..segments[0].end as usize]);
        partial[segments[1].start as usize..resumed as usize]
            .copy_from_slice(&body[segments[1].start as usize..resumed as usize]);
        std::fs::write(&part_path, &partial).expect("write partial");
        let meta = PartialMeta {
            etag: Some("\"v1\"".into()),
            last_modified: None,
            total_bytes: Some(total),
            segments: Some(segments.clone()),
        };
        write_meta(&meta_path, &meta).await.expect("write meta");

        let data = Arc::new(body);
        let ranges: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let data_ref = Arc::clone(&data);
        let recorded = Arc::clone(&ranges);
        let (base, server) = spawn_concurrent_server(move |head| {
            if let Some((start, end)) = range_in_head(head) {
                recorded.lock().expect("lock").push((start, end));
                let slice = &data_ref.as_slice()[start as usize..=end as usize];
                let content_range = format!("bytes {start}-{end}/{total}");
                response(
                    "206 Partial Content",
                    &[
                        ("Content-Range", &content_range),
                        ("ETag", "\"v1\""),
                        ("Accept-Ranges", "bytes"),
                    ],
                    slice,
                )
            } else {
                response(
                    "200 OK",
                    &[
                        ("ETag", "\"v1\""),
                        ("Accept-Ranges", "bytes"),
                        ("Content-Type", "application/octet-stream"),
                    ],
                    data_ref.as_slice(),
                )
            }
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/resume.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(path, final_path);
        let actual = std::fs::read(&path).expect("read");
        assert_eq!(actual.len(), data.len());
        if let Some(index) = actual
            .iter()
            .zip(data.iter())
            .position(|(left, right)| left != right)
        {
            panic!(
                "content differs at byte {index}: got {}, expected {}",
                actual[index], data[index]
            );
        }
        assert!(!part_path.exists());
        assert!(!meta_path.exists());

        let mut requested = ranges.lock().expect("lock").clone();
        requested.sort_unstable();
        let expected: Vec<(u64, u64)> = segments
            .iter()
            .filter(|segment| !segment.is_complete())
            .map(|segment| (segment.next, segment.end - 1))
            .collect();
        assert_eq!(requested, expected);
        assert!(requested.iter().all(|(start, _)| *start >= resumed));
        server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn falls_back_to_single_stream_when_server_ignores_ranges() {
        let dir = temp_dir("segmented-ignore");
        let body = Arc::new(pattern_body(SEGMENT_MIN_BYTES as usize + 17));
        let range_calls = Arc::new(AtomicUsize::new(0));
        let plain_calls = Arc::new(AtomicUsize::new(0));
        let data = Arc::clone(&body);
        let ranges = Arc::clone(&range_calls);
        let plain = Arc::clone(&plain_calls);
        let (base, server) = spawn_concurrent_server(move |head| {
            if range_in_head(head).is_some() {
                ranges.fetch_add(1, Ordering::SeqCst);
            } else {
                plain.fetch_add(1, Ordering::SeqCst);
            }
            response(
                "200 OK",
                &[("ETag", "\"v1\""), ("Accept-Ranges", "bytes")],
                data.as_slice(),
            )
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/file.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(
            std::fs::read(&path).expect("read").as_slice(),
            body.as_slice()
        );
        assert!(range_calls.load(Ordering::SeqCst) >= 1);
        assert!(plain_calls.load(Ordering::SeqCst) >= 2);
        assert!(!with_suffix(&path, ".part").exists());
        assert!(!with_suffix(&path, ".part.meta").exists());
        server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restarts_when_segment_response_has_a_different_validator() {
        let dir = temp_dir("segmented-restart");
        let old_body = Arc::new(pattern_body(SEGMENT_MIN_BYTES as usize));
        let range_calls = Arc::new(AtomicUsize::new(0));
        let plain_calls = Arc::new(AtomicUsize::new(0));
        let old = Arc::clone(&old_body);
        let ranges = Arc::clone(&range_calls);
        let plain = Arc::clone(&plain_calls);
        let (base, server) = spawn_concurrent_server(move |head| {
            if let Some((start, end)) = range_in_head(head) {
                ranges.fetch_add(1, Ordering::SeqCst);
                let slice = &old.as_slice()[start as usize..=end as usize];
                let content_range = format!("bytes {start}-{end}/{}", old.len());
                response(
                    "206 Partial Content",
                    &[
                        ("Content-Range", &content_range),
                        ("ETag", "\"v2\""),
                        ("Accept-Ranges", "bytes"),
                    ],
                    slice,
                )
            } else if plain.fetch_add(1, Ordering::SeqCst) == 0 {
                response(
                    "200 OK",
                    &[
                        ("ETag", "\"v1\""),
                        ("Accept-Ranges", "bytes"),
                        ("Content-Type", "application/octet-stream"),
                    ],
                    old.as_slice(),
                )
            } else {
                response("200 OK", &[("ETag", "\"v2\"")], b"new content")
            }
        });
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("{base}/file.bin"), &dir);
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = engine
            .download(&task, tx, CancellationToken::new())
            .await
            .expect("download");
        assert_eq!(
            std::fs::read(&path).expect("read").as_slice(),
            b"new content".as_slice()
        );
        assert!(range_calls.load(Ordering::SeqCst) >= 1);
        assert!(plain_calls.load(Ordering::SeqCst) >= 2);
        assert!(!with_suffix(&path, ".part").exists());
        assert!(!with_suffix(&path, ".part.meta").exists());
        server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_segmented_keeps_segments_and_cleanup_removes_them() {
        let dir = temp_dir("cancel-segmented");
        let total = SEGMENT_MIN_BYTES;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        workers.push(std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let head = read_request_head(&mut stream);
                            if let Some((start, end)) = range_in_head(&head) {
                                let len = end - start + 1;
                                let head_bytes = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head_bytes.as_bytes());
                                let first_chunk = 32 * 1024usize;
                                let _ = stream.write_all(&vec![b'x'; first_chunk]);
                                let _ = stream.flush();
                                std::thread::sleep(Duration::from_millis(800));
                                let _ = stream.write_all(&vec![b'x'; len as usize - first_chunk]);
                                let _ = stream.flush();
                            } else {
                                let head_bytes = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head_bytes.as_bytes());
                                let _ = stream.flush();
                            }
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        let server = TestServer {
            stop: stop_tx,
            handle: Some(handle),
        };
        let engine = HttpEngine::new(&dir);
        let task = task_for(&format!("http://{addr}/slow.bin"), &dir);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let watcher = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                    Ok(Some(EngineEvent::Progress(progress))) if progress.done_bytes > 0 => {
                        break;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => break,
                    Err(_) => continue,
                }
            }
            trigger.cancel();
        });
        let err = engine
            .download(&task, tx, cancel)
            .await
            .expect_err("should cancel");
        assert_eq!(err.code, ErrorCode::Cancelled);
        watcher.await.expect("watcher");

        let part = with_suffix(&dir.join("slow.bin"), ".part");
        let meta_path = with_suffix(&dir.join("slow.bin"), ".part.meta");
        assert!(part.exists(), "partial file should be kept");
        assert!(meta_path.exists(), "partial metadata should be kept");
        let meta = read_meta(&meta_path).await.expect("read meta");
        let segments = meta.segments.expect("segments saved");
        assert!(
            segments.iter().any(|segment| segment.done() > 0),
            "some segment progress should be saved"
        );

        engine.cleanup_partials(&task).await;
        assert!(!part.exists(), "cleanup should remove the partial file");
        assert!(!meta_path.exists(), "cleanup should remove metadata");
        server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
