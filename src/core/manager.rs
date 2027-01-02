//! Download manager: the single owner of task state and the database.
//!
//! The manager runs on a Tokio task, receives [`Command`]s from the UI,
//! dispatches engines, validates state transitions, persists changes and
//! forwards [`Event`]s back to the UI. It never depends on GPUI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

use crate::core::events::{
    Command, CommandReceiver, CommandSender, Event, EventReceiver, EventSender,
};
use crate::core::state::{
    ErrorCode, MediaInfo, Options, Progress, Status, Task, TaskError, TaskId, parse_http_url,
};
use crate::engines::{Engine, EngineEvent, EngineRegistry, select_engine};
use crate::storage::{AppPaths, Database, Settings};
use crate::tools::update::{self, ToolConfig, ToolDownloadProgress, load_cached_release};
use crate::tools::{ToolKind, ToolState, ToolStatus};

/// Minimum time between progress events sent to the UI for one task.
const UI_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Minimum time between progress writes to the database for one task.
const DB_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// Network timeout for downloading a preview thumbnail.
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest preview thumbnail accepted, in bytes.
const MAX_THUMBNAIL_BYTES: usize = 5 * 1024 * 1024;

static PREVIEW_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Channels used to talk to a running manager.
pub struct ManagerHandle {
    /// UI â†’ manager commands.
    pub commands: CommandSender,
    /// Manager â†’ UI events.
    pub events: EventReceiver,
}

/// Starts the download manager on the current Tokio runtime.
///
/// When `auto_start` is true, queued tasks are dispatched immediately after
/// startup recovery.
pub fn spawn_manager(
    db: Database,
    settings: Settings,
    config_path: Option<PathBuf>,
    engines: Arc<EngineRegistry>,
    auto_start: bool,
) -> ManagerHandle {
    let tool_config = ToolConfig::production(&AppPaths::resolve());
    spawn_manager_with_tools(db, settings, config_path, engines, auto_start, tool_config)
}

/// Starts the manager with an explicit tool configuration.
///
/// Production uses [`spawn_manager`]; tests pass isolated tool folders and
/// local release endpoints through this function.
pub fn spawn_manager_with_tools(
    db: Database,
    settings: Settings,
    config_path: Option<PathBuf>,
    engines: Arc<EngineRegistry>,
    auto_start: bool,
    tool_config: ToolConfig,
) -> ManagerHandle {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (worker_tx, worker_rx) = mpsc::unbounded_channel();

    let preview_client = reqwest::Client::builder()
        .user_agent(format!("Jalb/{}", env!("CARGO_PKG_VERSION")))
        .timeout(THUMBNAIL_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let preview_dir = std::env::temp_dir().join(format!(
        "jalb-previews-{}-{}",
        std::process::id(),
        PREVIEW_DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    let manager = Manager {
        db,
        settings: settings.normalized(),
        config_path,
        engines,
        tasks: HashMap::new(),
        running: HashMap::new(),
        events: event_tx,
        worker_tx,
        worker_rx,
        progress_emit: HashMap::new(),
        progress_persist: HashMap::new(),
        preview_client,
        preview_dir,
        preview_cancel: None,
        preview_thumbnail: None,
        tool_config,
        tool_status: ToolStatus::default(),
        tool_jobs: HashMap::new(),
    };

    tokio::spawn(async move {
        manager.run(command_rx, auto_start).await;
    });

    ManagerHandle {
        commands: command_tx,
        events: event_rx,
    }
}

enum WorkerMsg {
    Event(TaskId, EngineEvent),
    Finished(TaskId, Result<PathBuf, TaskError>),
    Preview {
        request_id: u64,
        result: Result<(MediaInfo, Option<PathBuf>), TaskError>,
    },
    ToolDetected {
        tool: ToolKind,
        path: Option<PathBuf>,
        version: Option<String>,
    },
    ToolState {
        tool: ToolKind,
        state: ToolState,
    },
    ToolFinished {
        tool: ToolKind,
        result: Result<ToolJobOutcome, TaskError>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolJobOutcome {
    Installed { path: PathBuf, version: String },
    UpToDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Pause,
    Cancel,
}

struct Running {
    cancel: CancellationToken,
    stopping: Option<StopKind>,
}

struct Manager {
    db: Database,
    settings: Settings,
    config_path: Option<PathBuf>,
    engines: Arc<EngineRegistry>,
    tasks: HashMap<TaskId, Task>,
    running: HashMap<TaskId, Running>,
    events: EventSender,
    worker_tx: mpsc::UnboundedSender<WorkerMsg>,
    worker_rx: mpsc::UnboundedReceiver<WorkerMsg>,
    progress_emit: HashMap<TaskId, Instant>,
    progress_persist: HashMap<TaskId, Instant>,
    preview_client: reqwest::Client,
    preview_dir: PathBuf,
    preview_cancel: Option<(u64, CancellationToken)>,
    preview_thumbnail: Option<PathBuf>,
    tool_config: ToolConfig,
    tool_status: ToolStatus,
    tool_jobs: HashMap<ToolKind, CancellationToken>,
}

impl Manager {
    async fn run(mut self, mut commands: CommandReceiver, auto_start: bool) {
        self.initialize();
        if auto_start {
            self.dispatch_queued();
        }

        loop {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(command) => self.handle_command(command).await,
                    None => break,
                },
                message = self.worker_rx.recv() => {
                    if let Some(message) = message {
                        self.handle_worker_msg(message).await;
                    }
                }
            }
        }

        // The UI side is gone: stop every running engine and preview.
        let running: Vec<Running> = self.running.drain().map(|(_, run)| run).collect();
        for run in running {
            run.cancel.cancel();
        }
        if let Some((_, cancel)) = self.preview_cancel.take() {
            cancel.cancel();
        }
        if let Some(path) = self.preview_thumbnail.take() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        for (_, cancel) in self.tool_jobs.drain() {
            cancel.cancel();
        }
        let _ = tokio::fs::remove_dir_all(&self.preview_dir).await;
    }

    fn initialize(&mut self) {
        if let Err(err) = self.db.recover_interrupted() {
            warn!("could not recover interrupted tasks: {err}");
        }
        match self.db.load_tasks() {
            Ok(tasks) => {
                self.tasks = tasks.into_iter().map(|task| (task.id, task)).collect();
            }
            Err(err) => warn!("could not load tasks: {err}"),
        }
        let mut snapshot: Vec<Task> = self.tasks.values().cloned().collect();
        snapshot.sort_by_key(|task| (task.created_at, task.id));
        self.emit(Event::Snapshot(snapshot));
        self.emit(Event::ToolsUpdated(self.tool_status.clone()));
        self.start_tool_detection();
    }

    fn start_tool_detection(&self) {
        for tool in ToolKind::ALL {
            let config = self.tool_config.clone();
            let worker_tx = self.worker_tx.clone();
            tokio::spawn(async move {
                let info = update::detect_tool(&config, tool).await;
                let _ = worker_tx.send(WorkerMsg::ToolDetected {
                    tool,
                    path: info.path,
                    version: info.version,
                });
            });
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Applies a state transition if the state machine allows it.
    fn transition(&mut self, id: TaskId, next: Status) -> bool {
        let Some(task) = self.tasks.get_mut(&id) else {
            return false;
        };
        if !task.status.can_transition_to(next) {
            debug!(
                task = id,
                from = ?task.status,
                to = ?next,
                "ignored invalid state transition"
            );
            return false;
        }
        task.status = next;
        if let Err(err) = self.db.update_status(id, next) {
            warn!(task = id, "could not save status: {err}");
        }
        self.emit(Event::StatusChanged(id, next));
        true
    }

    fn save_and_update(&mut self, id: TaskId) {
        let Some(task) = self.tasks.get(&id).cloned() else {
            return;
        };
        if let Err(err) = self.db.save_task(&task) {
            warn!(task = id, "could not save task: {err}");
        }
        self.emit(Event::Updated(task));
    }

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::Add { url, options } => self.handle_add(url, options),
            Command::Preview { request_id, url } => self.handle_preview(request_id, url),
            Command::CancelPreview { request_id } => self.handle_cancel_preview(request_id),
            Command::Pause(id) => self.handle_pause(id),
            Command::Resume(id) => self.handle_resume(id),
            Command::Cancel(id) => self.handle_cancel(id).await,
            Command::Retry(id) => self.handle_retry(id),
            Command::Remove(id) => self.handle_remove(id),
            Command::UpdateSettings(settings) => self.handle_update_settings(settings),
            Command::UpdateTool(tool) => self.handle_update_tool(tool),
            Command::CancelTool(tool) => self.handle_cancel_tool(tool),
        }
    }

    fn handle_preview(&mut self, request_id: u64, url: String) {
        self.cancel_active_preview();
        self.discard_preview_thumbnail();
        let trimmed = url.trim().to_string();
        let parsed = match parse_http_url(&trimmed) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(request = request_id, "preview rejected: {err}");
                self.emit(Event::PreviewFailed {
                    request_id,
                    error: err,
                });
                return;
            }
        };
        let engine = self
            .engines
            .get(select_engine(&trimmed, &Options::default()));
        let cancel = CancellationToken::new();
        self.preview_cancel = Some((request_id, cancel.clone()));
        let client = self.preview_client.clone();
        let preview_dir = self.preview_dir.clone();
        let worker_tx = self.worker_tx.clone();
        tokio::spawn(async move {
            let result = run_preview(engine, parsed, request_id, cancel, client, preview_dir).await;
            let _ = worker_tx.send(WorkerMsg::Preview { request_id, result });
        });
    }

    fn handle_cancel_preview(&mut self, request_id: u64) {
        let active = matches!(&self.preview_cancel, Some((active, _)) if *active == request_id);
        if !active {
            return;
        }
        self.cancel_active_preview();
        self.discard_preview_thumbnail();
    }

    /// Cancels the in-flight preview, if any, without emitting an event.
    fn cancel_active_preview(&mut self) {
        if let Some((_, cancel)) = self.preview_cancel.take() {
            cancel.cancel();
        }
    }

    /// Removes the last thumbnail cached for the UI.
    fn discard_preview_thumbnail(&mut self) {
        if let Some(path) = self.preview_thumbnail.take() {
            tokio::spawn(async move {
                let _ = tokio::fs::remove_file(path).await;
            });
        }
    }

    fn handle_preview_result(
        &mut self,
        request_id: u64,
        result: Result<(MediaInfo, Option<PathBuf>), TaskError>,
    ) {
        let active = matches!(&self.preview_cancel, Some((active, _)) if *active == request_id);
        if !active {
            // A newer request superseded this one, or it was cancelled.
            if let Ok((_, Some(path))) = result {
                tokio::spawn(async move {
                    let _ = tokio::fs::remove_file(path).await;
                });
            }
            return;
        }
        self.preview_cancel = None;
        match result {
            Ok((info, thumbnail)) => {
                self.discard_preview_thumbnail();
                self.preview_thumbnail = thumbnail.clone();
                self.emit(Event::PreviewReady {
                    request_id,
                    info,
                    thumbnail,
                });
            }
            Err(error) => self.emit(Event::PreviewFailed { request_id, error }),
        }
    }

    fn handle_add(&mut self, url: String, options: crate::core::state::Options) {
        let trimmed = url.trim().to_string();
        if let Err(err) = parse_http_url(&trimmed) {
            warn!("ignored invalid URL: {err}");
            return;
        }
        let engine = select_engine(&trimmed, &options);
        let task = Task::new_queued(trimmed, engine, options);
        let id = match self.db.insert_task(&task) {
            Ok(id) => id,
            Err(err) => {
                warn!("could not create task: {err}");
                return;
            }
        };
        let mut task = task;
        task.id = id;
        self.tasks.insert(id, task.clone());
        self.emit(Event::Added(task));
        self.dispatch_queued();
    }

    fn handle_pause(&mut self, id: TaskId) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            warn!(task = id, "ignored Pause for unknown task");
            return;
        };
        match status {
            Status::Queued => {
                self.transition(id, Status::Paused);
            }
            status if status.is_active() => {
                if let Some(run) = self.running.get_mut(&id) {
                    if run.stopping != Some(StopKind::Cancel) {
                        run.stopping = Some(StopKind::Pause);
                    }
                    run.cancel.cancel();
                }
                self.transition(id, Status::Paused);
            }
            _ => warn!(task = id, ?status, "ignored Pause"),
        }
    }

    fn handle_resume(&mut self, id: TaskId) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            warn!(task = id, "ignored Resume for unknown task");
            return;
        };
        if status != Status::Paused {
            warn!(task = id, ?status, "ignored Resume");
            return;
        }
        if self.transition(id, Status::Queued) {
            self.dispatch_queued();
        }
    }

    async fn handle_cancel(&mut self, id: TaskId) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            warn!(task = id, "ignored Cancel for unknown task");
            return;
        };
        match status {
            status if status.is_active() => {
                if let Some(run) = self.running.get_mut(&id) {
                    run.stopping = Some(StopKind::Cancel);
                    run.cancel.cancel();
                }
                self.transition(id, Status::Cancelled);
                // Cleanup and progress reset happen once the worker reports
                // that its process has exited.
            }
            Status::Queued | Status::Paused => {
                if self.transition(id, Status::Cancelled) {
                    self.reset_cancelled(id).await;
                }
            }
            _ => warn!(task = id, ?status, "ignored Cancel"),
        }
    }

    /// Removes partial files of a task that is no longer running and resets
    /// its progress.
    async fn reset_cancelled(&mut self, id: TaskId) {
        let Some(task) = self.tasks.get(&id).cloned() else {
            return;
        };
        let engine = self.engines.get(task.engine);
        engine.cleanup_partials(&task).await;
        if let Some(task) = self.tasks.get_mut(&id) {
            task.progress = Progress::default();
            task.error = None;
        }
        self.progress_emit.remove(&id);
        self.progress_persist.remove(&id);
        self.save_and_update(id);
    }

    fn handle_retry(&mut self, id: TaskId) {
        let Some(task) = self.tasks.get(&id) else {
            warn!(task = id, "ignored Retry for unknown task");
            return;
        };
        if task.status != Status::Failed {
            warn!(task = id, status = ?task.status, "ignored Retry");
            return;
        }
        {
            let Some(task) = self.tasks.get_mut(&id) else {
                return;
            };
            task.progress = Progress::default();
            task.error = None;
        }
        if self.transition(id, Status::Queued) {
            self.save_and_update(id);
            self.dispatch_queued();
        }
    }

    fn handle_remove(&mut self, id: TaskId) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            warn!(task = id, "ignored Remove for unknown task");
            return;
        };
        if self.running.contains_key(&id) {
            warn!(
                task = id,
                "ignored Remove while the engine is still stopping"
            );
            return;
        }
        if !status.is_removable() {
            warn!(task = id, ?status, "ignored Remove for unfinished task");
            return;
        }
        if let Err(err) = self.db.delete_task(id) {
            warn!(task = id, "could not delete task: {err}");
            return;
        }
        self.tasks.remove(&id);
        self.progress_emit.remove(&id);
        self.progress_persist.remove(&id);
        self.emit(Event::Removed(id));
    }

    fn handle_update_settings(&mut self, settings: Settings) {
        let settings = settings.normalized();
        if let Some(path) = &self.config_path
            && let Err(err) = settings.save(path)
        {
            warn!("could not save settings: {err}");
        }
        self.settings = settings.clone();
        self.engines.set_speed_limit(settings.speed_limit_kbps);
        self.emit(Event::SettingsChanged(settings));
        self.dispatch_queued();
    }

    fn handle_update_tool(&mut self, tool: ToolKind) {
        if !tool.is_managed() {
            warn!(tool = tool.id(), "ignored UpdateTool for unmanaged tool");
            return;
        }
        if self.tool_jobs.contains_key(&tool) {
            return;
        }
        self.start_tool_job(tool, false);
    }

    fn handle_cancel_tool(&mut self, tool: ToolKind) {
        if let Some(cancel) = self.tool_jobs.get(&tool) {
            cancel.cancel();
        }
    }

    fn start_tool_job(&mut self, tool: ToolKind, prefer_cache: bool) {
        let cancel = CancellationToken::new();
        self.tool_jobs.insert(tool, cancel.clone());
        let info = self.tool_status.get_mut(tool);
        info.state = ToolState::Checking;
        self.emit(Event::ToolsUpdated(self.tool_status.clone()));
        let config = self.tool_config.clone();
        let worker_tx = self.worker_tx.clone();
        let installed_version = if prefer_cache {
            None
        } else {
            self.tool_status.get(tool).version.clone()
        };
        tokio::spawn(async move {
            let result = run_tool_job(
                &config,
                tool,
                installed_version,
                prefer_cache,
                cancel,
                worker_tx.clone(),
            )
            .await;
            let _ = worker_tx.send(WorkerMsg::ToolFinished { tool, result });
        });
    }

    fn handle_tool_detected(
        &mut self,
        tool: ToolKind,
        path: Option<PathBuf>,
        version: Option<String>,
    ) {
        let active = self.tool_jobs.contains_key(&tool);
        let missing = path.is_none();
        let info = self.tool_status.get_mut(tool);
        info.path = path;
        info.version = version;
        if !active {
            info.state = if missing {
                ToolState::Missing
            } else {
                ToolState::Ready
            };
        }
        self.emit(Event::ToolsUpdated(self.tool_status.clone()));
        if !active && missing && tool.is_managed() && self.tool_config.auto_install {
            self.start_tool_job(tool, true);
        }
    }

    fn handle_tool_state(&mut self, tool: ToolKind, state: ToolState) {
        self.tool_status.get_mut(tool).state = state;
        self.emit(Event::ToolsUpdated(self.tool_status.clone()));
    }

    fn handle_tool_finished(&mut self, tool: ToolKind, result: Result<ToolJobOutcome, TaskError>) {
        self.tool_jobs.remove(&tool);
        let info = self.tool_status.get_mut(tool);
        match result {
            Ok(ToolJobOutcome::Installed { path, version }) => {
                info.path = Some(path);
                info.version = Some(version);
                info.state = ToolState::Ready;
            }
            Ok(ToolJobOutcome::UpToDate) => {
                info.state = ToolState::UpToDate;
            }
            Err(error) if error.code == ErrorCode::Cancelled => {
                info.state = if info.path.is_some() {
                    ToolState::Ready
                } else {
                    ToolState::Missing
                };
            }
            Err(error) => {
                warn!(tool = tool.id(), "tool update failed: {error}");
                info.state = ToolState::Failed(error);
            }
        }
        self.emit(Event::ToolsUpdated(self.tool_status.clone()));
    }

    fn dispatch_queued(&mut self) {
        let limit = self.settings.max_concurrent.max(1) as usize;
        loop {
            if self.running.len() >= limit {
                break;
            }
            let mut queued: Vec<(i64, TaskId)> = self
                .tasks
                .values()
                .filter(|task| task.status == Status::Queued)
                .map(|task| (task.created_at, task.id))
                .collect();
            queued.sort();
            let Some(id) = queued
                .into_iter()
                .map(|(_, id)| id)
                .find(|id| !self.running.contains_key(id))
            else {
                break;
            };
            if !self.transition(id, Status::Fetching) {
                break;
            }
            let Some(task) = self.tasks.get(&id) else {
                break;
            };
            let mut job = task.clone();
            if job.options.output_dir.is_none() {
                job.options.output_dir = Some(self.settings.resolved_download_dir());
            }
            let cancel = CancellationToken::new();
            self.running.insert(
                id,
                Running {
                    cancel: cancel.clone(),
                    stopping: None,
                },
            );
            self.progress_emit.remove(&id);
            self.progress_persist.remove(&id);
            let engine = self.engines.get(job.engine);
            let worker_tx = self.worker_tx.clone();
            tokio::spawn(run_worker(engine, job, cancel, worker_tx));
        }
    }

    async fn handle_worker_msg(&mut self, message: WorkerMsg) {
        match message {
            WorkerMsg::Event(id, event) => self.handle_engine_event(id, event),
            WorkerMsg::Finished(id, result) => self.handle_finished(id, result).await,
            WorkerMsg::Preview { request_id, result } => {
                self.handle_preview_result(request_id, result)
            }
            WorkerMsg::ToolDetected {
                tool,
                path,
                version,
            } => self.handle_tool_detected(tool, path, version),
            WorkerMsg::ToolState { tool, state } => self.handle_tool_state(tool, state),
            WorkerMsg::ToolFinished { tool, result } => self.handle_tool_finished(tool, result),
        }
    }

    fn handle_engine_event(&mut self, id: TaskId, event: EngineEvent) {
        let Some(task) = self.tasks.get(&id) else {
            return;
        };
        let stopping = self
            .running
            .get(&id)
            .map(|run| run.stopping.is_some())
            .unwrap_or(true);
        if !task.status.is_active() || stopping {
            return;
        }

        match event {
            EngineEvent::Title(title) => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.title = Some(title);
                }
                self.save_and_update(id);
            }
            EngineEvent::Stage(stage) => {
                self.enter_download_stage(id, &stage);
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.progress.stage = Some(stage);
                }
                if let Some(task) = self.tasks.get(&id).cloned() {
                    self.db_progress_throttled(&task, true);
                    self.emit(Event::Progress(id, task.progress));
                }
            }
            EngineEvent::Progress(progress) => {
                if let Some(stage) = progress.stage.as_deref() {
                    self.enter_download_stage(id, stage);
                }
                let Some(task) = self.tasks.get_mut(&id) else {
                    return;
                };
                let previous = task.progress.clone();
                let stage = progress.stage.clone().or_else(|| previous.stage.clone());
                let total_bytes = progress.total_bytes.or(previous.total_bytes);
                let items_total = progress.items_total.or(previous.items_total);
                task.progress = Progress {
                    done_bytes: progress.done_bytes,
                    total_bytes,
                    speed_bps: progress.speed_bps,
                    eta_secs: progress.eta_secs,
                    stage,
                    items_done: progress.items_done.or(previous.items_done),
                    items_total,
                };
                let snapshot = task.clone();
                self.db_progress_throttled(&snapshot, false);
                self.emit_progress_throttled(&snapshot, false);
            }
        }
    }

    /// Moves a task from `Fetching` into `Downloading`, and from
    /// `Downloading` into `Processing` when a post-processing stage starts.
    fn enter_download_stage(&mut self, id: TaskId, stage: &str) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            return;
        };
        if status == Status::Fetching {
            self.transition(id, Status::Downloading);
        }
        let is_postprocess = !matches!(stage, "download" | "fetching" | "completed");
        if is_postprocess
            && self.tasks.get(&id).map(|task| task.status) == Some(Status::Downloading)
        {
            self.transition(id, Status::Processing);
        }
    }

    fn db_progress_throttled(&mut self, task: &Task, force: bool) {
        let now = Instant::now();
        let due = force
            || self
                .progress_persist
                .get(&task.id)
                .map(|last| now.duration_since(*last) >= DB_PROGRESS_INTERVAL)
                .unwrap_or(true);
        if due {
            self.progress_persist.insert(task.id, now);
            if let Err(err) = self.db.update_progress(task.id, &task.progress) {
                warn!(task = task.id, "could not save progress: {err}");
            }
        }
    }

    fn emit_progress_throttled(&mut self, task: &Task, force: bool) {
        let now = Instant::now();
        let due = force
            || self
                .progress_emit
                .get(&task.id)
                .map(|last| now.duration_since(*last) >= UI_PROGRESS_INTERVAL)
                .unwrap_or(true);
        if due {
            self.progress_emit.insert(task.id, now);
            self.emit(Event::Progress(task.id, task.progress.clone()));
        }
    }

    async fn handle_finished(&mut self, id: TaskId, result: Result<PathBuf, TaskError>) {
        let Some(run) = self.running.remove(&id) else {
            return;
        };
        if !self.tasks.contains_key(&id) {
            return;
        }

        match result {
            Ok(path) => match run.stopping {
                Some(StopKind::Cancel) => {
                    // The cancel request wins; the task is already cancelled.
                }
                Some(StopKind::Pause) => {
                    // The download finished just as pause was requested. Keep
                    // the completed file rather than discarding real work.
                    self.complete_task(id, path);
                }
                None => self.complete_task(id, path),
            },
            Err(err) => match run.stopping {
                Some(StopKind::Cancel) => {
                    self.reset_cancelled(id).await;
                }
                Some(StopKind::Pause) => {
                    // Status is already Paused; partial files are kept.
                }
                None => {
                    if err.code == ErrorCode::Cancelled {
                        if self.transition(id, Status::Cancelled) {
                            self.reset_cancelled(id).await;
                        }
                    } else {
                        self.fail_task(id, err);
                    }
                }
            },
        }
        self.dispatch_queued();
    }

    fn complete_task(&mut self, id: TaskId, path: PathBuf) {
        let Some(status) = self.tasks.get(&id).map(|task| task.status) else {
            return;
        };
        if status == Status::Fetching {
            self.transition(id, Status::Downloading);
        }
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        task.output_path = Some(path);
        if let Some(total) = task.progress.total_bytes {
            task.progress.done_bytes = total;
        }
        if let Some(total) = task.progress.items_total {
            task.progress.items_done = Some(total);
        }
        task.progress.stage = Some("completed".into());
        task.progress.speed_bps = None;
        task.progress.eta_secs = None;
        task.error = None;
        let current = task.status;
        if current == Status::Completed {
            self.save_and_update(id);
            return;
        }
        // Paused can race with completion; the file is on disk, so finish.
        if !current.can_transition_to(Status::Completed) && current == Status::Paused {
            if let Some(task) = self.tasks.get_mut(&id) {
                task.status = Status::Completed;
            }
            if let Err(err) = self.db.update_status(id, Status::Completed) {
                warn!(task = id, "could not save status: {err}");
            }
            self.emit(Event::StatusChanged(id, Status::Completed));
            self.save_and_update(id);
            return;
        }
        if self.transition(id, Status::Completed) {
            self.save_and_update(id);
        }
    }

    fn fail_task(&mut self, id: TaskId, err: TaskError) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.error = Some(err.clone());
            task.progress.speed_bps = None;
            task.progress.eta_secs = None;
        }
        if self.transition(id, Status::Failed) {
            self.save_and_update(id);
            self.emit(Event::Failed(id, err));
        }
    }
}

/// Probes a URL for preview metadata and downloads its thumbnail, if any, to a
/// local cache file. A failed thumbnail download never fails the preview.
async fn run_preview(
    engine: Arc<dyn Engine>,
    url: Url,
    request_id: u64,
    cancel: CancellationToken,
    client: reqwest::Client,
    preview_dir: PathBuf,
) -> Result<(MediaInfo, Option<PathBuf>), TaskError> {
    let info = engine.probe(&url, &cancel).await?;
    if cancel.is_cancelled() {
        return Err(TaskError::code(ErrorCode::Cancelled));
    }
    let thumbnail = match info.thumbnail.as_deref() {
        Some(raw) => match parse_http_url(raw) {
            Ok(thumbnail_url) => {
                match download_thumbnail(&client, thumbnail_url, request_id, &cancel, &preview_dir)
                    .await
                {
                    Ok(path) => Some(path),
                    Err(err) if err.code == ErrorCode::Cancelled => return Err(err),
                    Err(err) => {
                        debug!(
                            request = request_id,
                            "could not download preview thumbnail: {err}"
                        );
                        None
                    }
                }
            }
            Err(err) => {
                debug!(request = request_id, "ignored invalid thumbnail URL: {err}");
                None
            }
        },
        None => None,
    };
    Ok((info, thumbnail))
}

/// Downloads a preview thumbnail into `dir` with strict size and type limits.
async fn download_thumbnail(
    client: &reqwest::Client,
    url: Url,
    request_id: u64,
    cancel: &CancellationToken,
    dir: &Path,
) -> Result<PathBuf, TaskError> {
    let send = client.get(url).send();
    tokio::pin!(send);
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(TaskError::code(ErrorCode::Cancelled)),
        result = &mut send => result.map_err(|err| {
            TaskError::new(ErrorCode::Network, format!("thumbnail request failed: {err}"))
        })?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(TaskError::new(
            ErrorCode::Network,
            format!("thumbnail status {}", status.as_u16()),
        ));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let extension = if content_type.starts_with("image/png") {
        "png"
    } else if content_type.starts_with("image/jpeg") {
        "jpg"
    } else if content_type.starts_with("image/webp") {
        "webp"
    } else if content_type.starts_with("image/gif") {
        "gif"
    } else {
        return Err(TaskError::new(
            ErrorCode::Unsupported,
            "thumbnail response is not an image",
        ));
    };
    if let Some(length) = response.content_length()
        && length > MAX_THUMBNAIL_BYTES as u64
    {
        return Err(TaskError::new(
            ErrorCode::Io,
            "thumbnail exceeds size limit",
        ));
    }
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("create preview folder: {err}")))?;
    let path = dir.join(format!("preview-{request_id}.{extension}"));
    let mut file = tokio::fs::File::create(&path)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("create thumbnail: {err}")))?;
    let mut stream = response.bytes_stream();
    let mut total = 0usize;
    let mut failed = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                failed = Some(TaskError::code(ErrorCode::Cancelled));
                break;
            }
            chunk = stream.next() => chunk,
        };
        match next {
            Some(Ok(chunk)) => {
                total += chunk.len();
                if total > MAX_THUMBNAIL_BYTES {
                    failed = Some(TaskError::new(
                        ErrorCode::Io,
                        "thumbnail exceeds size limit",
                    ));
                    break;
                }
                if let Err(err) = file.write_all(&chunk).await {
                    failed = Some(TaskError::new(
                        ErrorCode::Io,
                        format!("write thumbnail: {err}"),
                    ));
                    break;
                }
            }
            Some(Err(err)) => {
                failed = Some(TaskError::new(
                    ErrorCode::Network,
                    format!("thumbnail download failed: {err}"),
                ));
                break;
            }
            None => break,
        }
    }
    if failed.is_none()
        && let Err(err) = file.flush().await
    {
        failed = Some(TaskError::new(
            ErrorCode::Io,
            format!("write thumbnail: {err}"),
        ));
    }
    drop(file);
    if let Some(err) = failed {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(err);
    }
    Ok(path)
}

/// Runs one engine download and forwards its events and final result to the
/// manager.
async fn run_worker(
    engine: Arc<dyn Engine>,
    task: Task,
    cancel: CancellationToken,
    msg_tx: mpsc::UnboundedSender<WorkerMsg>,
) {
    let id = task.id;
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<EngineEvent>();
    let work = engine.download(&task, ev_tx, cancel);
    tokio::pin!(work);

    let mut events_open = true;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut work => break result,
            event = ev_rx.recv(), if events_open => match event {
                Some(event) => {
                    let _ = msg_tx.send(WorkerMsg::Event(id, event));
                }
                None => events_open = false,
            }
        }
    };
    while let Ok(event) = ev_rx.try_recv() {
        let _ = msg_tx.send(WorkerMsg::Event(id, event));
    }
    let _ = msg_tx.send(WorkerMsg::Finished(id, result));
}

async fn run_tool_job(
    config: &ToolConfig,
    tool: ToolKind,
    installed_version: Option<String>,
    prefer_cache: bool,
    cancel: CancellationToken,
    worker_tx: mpsc::UnboundedSender<WorkerMsg>,
) -> Result<ToolJobOutcome, TaskError> {
    let release = if prefer_cache {
        match load_cached_release(config, tool) {
            Some(release) => release,
            None => update::fetch_latest_release(config, tool, &cancel).await?,
        }
    } else {
        update::fetch_latest_release(config, tool, &cancel).await?
    };
    if let Some(local) = installed_version.as_deref()
        && !update::remote_is_newer(&release.version, local)
    {
        return Ok(ToolJobOutcome::UpToDate);
    }
    let progress_tx = worker_tx.clone();
    let path = update::download_and_install(config, tool, &release, &cancel, |progress| {
        let state = match progress {
            ToolDownloadProgress::Downloading {
                done_bytes,
                total_bytes,
            } => ToolState::Downloading {
                done_bytes,
                total_bytes,
            },
            ToolDownloadProgress::Verifying => ToolState::Verifying,
        };
        let _ = progress_tx.send(WorkerMsg::ToolState { tool, state });
    })
    .await?;
    Ok(ToolJobOutcome::Installed {
        path,
        version: release.version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::{EngineKind, Options};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    enum FakePlan {
        ImmediateOk(PathBuf),
        Wait(oneshot::Receiver<Result<PathBuf, TaskError>>),
    }

    enum FakeProbe {
        Immediate(Result<MediaInfo, TaskError>),
        Wait(oneshot::Receiver<Result<MediaInfo, TaskError>>),
    }

    struct FakeEngine {
        plans: Mutex<VecDeque<FakePlan>>,
        probes: Mutex<VecDeque<FakeProbe>>,
        started: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        cleaned: AtomicUsize,
        probe_started: AtomicUsize,
        probe_cancelled: AtomicUsize,
        last_output_dir: Mutex<Option<PathBuf>>,
    }

    impl FakeEngine {
        fn new() -> Self {
            Self {
                plans: Mutex::new(VecDeque::new()),
                probes: Mutex::new(VecDeque::new()),
                started: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                cleaned: AtomicUsize::new(0),
                probe_started: AtomicUsize::new(0),
                probe_cancelled: AtomicUsize::new(0),
                last_output_dir: Mutex::new(None),
            }
        }

        fn push(&self, plan: FakePlan) {
            self.plans.lock().expect("plans").push_back(plan);
        }

        fn push_probe(&self, probe: FakeProbe) {
            self.probes.lock().expect("probes").push_back(probe);
        }
    }

    #[async_trait::async_trait]
    impl Engine for FakeEngine {
        fn kind(&self) -> EngineKind {
            EngineKind::Ytdlp
        }

        async fn probe(
            &self,
            _url: &url::Url,
            cancel: &CancellationToken,
        ) -> Result<crate::core::state::MediaInfo, TaskError> {
            self.probe_started.fetch_add(1, Ordering::SeqCst);
            let plan = self
                .probes
                .lock()
                .expect("probes")
                .pop_front()
                .unwrap_or_else(|| FakeProbe::Immediate(Ok(Default::default())));
            match plan {
                FakeProbe::Immediate(result) => {
                    tokio::task::yield_now().await;
                    result
                }
                FakeProbe::Wait(rx) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            self.probe_cancelled.fetch_add(1, Ordering::SeqCst);
                            Err(TaskError::code(ErrorCode::Cancelled))
                        }
                        result = rx => result.unwrap_or_else(|_| {
                            Err(TaskError::new(ErrorCode::Unknown, "test channel closed"))
                        }),
                    }
                }
            }
        }

        async fn download(
            &self,
            task: &Task,
            events: mpsc::UnboundedSender<EngineEvent>,
            cancel: CancellationToken,
        ) -> Result<PathBuf, TaskError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.started.fetch_add(1, Ordering::SeqCst);
            if let Some(dir) = &task.options.output_dir {
                *self.last_output_dir.lock().expect("dir") = Some(dir.clone());
            }
            let _ = events.send(EngineEvent::Title(format!("Task {}", task.id)));
            let _ = events.send(EngineEvent::Progress(Progress {
                done_bytes: 10,
                total_bytes: Some(100),
                speed_bps: Some(50.0),
                eta_secs: Some(2),
                stage: Some("download".into()),
                ..Default::default()
            }));

            let plan = self
                .plans
                .lock()
                .expect("plans")
                .pop_front()
                .unwrap_or_else(|| FakePlan::ImmediateOk(PathBuf::from("default.bin")));
            let result = match plan {
                FakePlan::ImmediateOk(path) => {
                    tokio::task::yield_now().await;
                    Ok(path)
                }
                FakePlan::Wait(rx) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(TaskError::code(ErrorCode::Cancelled)),
                        result = rx => result.unwrap_or_else(|_| {
                            Err(TaskError::new(ErrorCode::Unknown, "test channel closed"))
                        }),
                    }
                }
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }

        async fn cleanup_partials(&self, task: &Task) {
            let _ = task;
            self.cleaned.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn test_settings() -> Settings {
        Settings {
            download_dir: String::new(),
            max_concurrent: 3,
            speed_limit_kbps: 0,
            theme: "system".into(),
            language: "en".into(),
        }
    }

    fn temp_path(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "jalb-manager-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn add_command(engine: Option<EngineKind>, url: &str) -> Command {
        Command::Add {
            url: url.into(),
            options: Options {
                engine,
                ..Default::default()
            },
        }
    }

    async fn wait_event<F>(rx: &mut EventReceiver, mut matches: F) -> Event
    where
        F: FnMut(&Event) -> bool,
    {
        let wait = async {
            loop {
                match rx.recv().await {
                    Some(event) if matches(&event) => return event,
                    Some(_) => continue,
                    None => panic!("event channel closed"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("timed out waiting for event")
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let wait = async {
            loop {
                if condition() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("timed out waiting for condition");
    }

    fn test_tool_config(label: &str) -> ToolConfig {
        let dir = temp_path(&format!("tools-{label}"));
        ToolConfig::test(dir.join("tools"), dir.join("cache"))
    }

    fn spawn(
        fake: &Arc<FakeEngine>,
        settings: Settings,
        config_path: Option<PathBuf>,
        auto_start: bool,
    ) -> ManagerHandle {
        let db = Database::open_in_memory().expect("db");
        let registry = Arc::new(EngineRegistry::new(
            fake.clone(),
            fake.clone(),
            fake.clone(),
        ));
        let tool_config = test_tool_config("spawn");
        spawn_manager_with_tools(db, settings, config_path, registry, auto_start, tool_config)
    }

    #[tokio::test]
    async fn add_dispatches_reports_progress_and_completes() {
        let fake = Arc::new(FakeEngine::new());
        let out = temp_path("complete");
        fake.push(FakePlan::ImmediateOk(out.join("video.mp4")));
        let mut handle = spawn(&fake, test_settings(), None, true);

        let snapshot = wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        assert_eq!(snapshot, Event::Snapshot(Vec::new()));

        handle
            .commands
            .send(add_command(None, "https://example.com/watch?v=1"))
            .expect("send add");

        let added = wait_event(&mut handle.events, |ev| matches!(ev, Event::Added(_))).await;
        let Event::Added(task) = added else {
            unreachable!()
        };
        assert_eq!(task.engine, EngineKind::Ytdlp);
        assert_eq!(task.status, Status::Queued);

        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Fetching))
        })
        .await;
        let titled = wait_event(&mut handle.events, |ev| matches!(ev, Event::Updated(_))).await;
        let Event::Updated(task) = titled else {
            unreachable!()
        };
        let expected_title = format!("Task {}", task.id);
        assert_eq!(task.title.as_deref(), Some(expected_title.as_str()));
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Downloading))
        })
        .await;

        let completed = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Completed))
        })
        .await;
        assert_eq!(completed, Event::StatusChanged(task.id, Status::Completed));
        let updated = wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::Updated(t) if t.status == Status::Completed),
        )
        .await;
        let Event::Updated(task) = updated else {
            unreachable!()
        };
        assert_eq!(task.output_path, Some(out.join("video.mp4")));
        assert_eq!(task.progress.done_bytes, 100);
        assert_eq!(task.progress.stage.as_deref(), Some("completed"));
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
        let dir = fake.last_output_dir.lock().expect("dir").clone();
        assert!(dir.is_some_and(|d| !d.as_os_str().is_empty()));
        let _ = std::fs::remove_dir_all(&out);
    }

    #[tokio::test]
    async fn invalid_url_is_ignored() {
        let fake = Arc::new(FakeEngine::new());
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        handle
            .commands
            .send(add_command(None, "file:///etc/passwd"))
            .expect("send");
        handle
            .commands
            .send(Command::Pause(999))
            .expect("send pause");
        // A valid command afterwards proves the invalid ones were ignored.
        fake.push(FakePlan::ImmediateOk(PathBuf::from("ok.bin")));
        handle
            .commands
            .send(add_command(None, "https://example.com/file.zip"))
            .expect("send");
        let added = wait_event(&mut handle.events, |ev| matches!(ev, Event::Added(_))).await;
        let Event::Added(task) = added else {
            unreachable!()
        };
        assert_eq!(task.engine, EngineKind::Http);
    }

    #[tokio::test]
    async fn pause_resume_and_cancel_control_worker() {
        let fake = Arc::new(FakeEngine::new());
        let (first_tx, first_rx) = oneshot::channel();
        let (second_tx, second_rx) = oneshot::channel();
        fake.push(FakePlan::Wait(first_rx));
        fake.push(FakePlan::Wait(second_rx));
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        handle
            .commands
            .send(add_command(None, "https://example.com/v"))
            .expect("add");
        let added = wait_event(&mut handle.events, |ev| matches!(ev, Event::Added(_))).await;
        let Event::Added(task) = added else {
            unreachable!()
        };
        let id = task.id;
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Downloading))
        })
        .await;

        handle.commands.send(Command::Pause(id)).expect("pause");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Paused))
        })
        .await;
        // Release the engine; its cancellation result must not change status.
        let _ = first_tx.send(Ok(PathBuf::from("late.bin")));
        wait_until(|| {
            fake.active.load(Ordering::SeqCst) == 0 && fake.cleaned.load(Ordering::SeqCst) == 0
        })
        .await;

        // Pause on an already paused task is ignored; Resume requeues.
        handle
            .commands
            .send(Command::Pause(id))
            .expect("pause again");
        handle.commands.send(Command::Resume(id)).expect("resume");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Queued))
        })
        .await;
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Downloading))
        })
        .await;
        assert_eq!(fake.started.load(Ordering::SeqCst), 2);

        handle.commands.send(Command::Cancel(id)).expect("cancel");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Cancelled))
        })
        .await;
        let _ = second_tx.send(Err(TaskError::new(ErrorCode::Network, "x")));
        wait_until(|| fake.cleaned.load(Ordering::SeqCst) == 1).await;
        let updated = wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::Updated(t) if t.id == id && t.status == Status::Cancelled),
        )
        .await;
        let Event::Updated(task) = updated else {
            unreachable!()
        };
        assert_eq!(task.progress.done_bytes, 0);
        assert!(task.error.is_none());
    }

    #[tokio::test]
    async fn paused_task_can_be_cancelled_directly() {
        let fake = Arc::new(FakeEngine::new());
        let (tx, rx) = oneshot::channel();
        fake.push(FakePlan::Wait(rx));
        let mut handle = spawn(&fake, test_settings(), None, false);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        handle
            .commands
            .send(add_command(None, "https://example.com/v"))
            .expect("add");
        let Event::Added(task) =
            wait_event(&mut handle.events, |ev| matches!(ev, Event::Added(_))).await
        else {
            unreachable!()
        };
        let id = task.id;
        // auto_start is false, so start manually through pause/resume.
        handle
            .commands
            .send(Command::Resume(id))
            .expect("resume ignored");
        handle
            .commands
            .send(Command::Pause(id))
            .expect("pause queued");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Paused))
        })
        .await;
        handle.commands.send(Command::Cancel(id)).expect("cancel");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Cancelled))
        })
        .await;
        wait_until(|| fake.cleaned.load(Ordering::SeqCst) == 1).await;
        let _ = tx.send(Ok(PathBuf::from("unused.bin")));
    }

    #[tokio::test]
    async fn concurrency_limit_is_respected() {
        let fake = Arc::new(FakeEngine::new());
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        fake.push(FakePlan::Wait(rx1));
        fake.push(FakePlan::Wait(rx2));
        let settings = Settings {
            max_concurrent: 1,
            ..test_settings()
        };
        let mut handle = spawn(&fake, settings, None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        handle
            .commands
            .send(add_command(None, "https://example.com/1"))
            .expect("add 1");
        handle
            .commands
            .send(add_command(None, "https://example.com/2"))
            .expect("add 2");
        wait_until(|| fake.active.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
        assert_eq!(fake.max_active.load(Ordering::SeqCst), 1);

        let _ = tx1.send(Ok(PathBuf::from("one.bin")));
        wait_until(|| fake.started.load(Ordering::SeqCst) == 2).await;
        assert!(fake.max_active.load(Ordering::SeqCst) <= 1);
        let _ = tx2.send(Ok(PathBuf::from("two.bin")));
        wait_until(|| fake.active.load(Ordering::SeqCst) == 0).await;

        // Increasing the limit lets queued work start right away.
        let (tx3, rx3) = oneshot::channel();
        fake.push(FakePlan::Wait(rx3));
        handle
            .commands
            .send(Command::UpdateSettings(Settings {
                max_concurrent: 4,
                ..test_settings()
            }))
            .expect("settings");
        let changed = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::SettingsChanged(_))
        })
        .await;
        assert_eq!(
            changed,
            Event::SettingsChanged(Settings {
                max_concurrent: 4,
                ..test_settings()
            })
        );
        handle
            .commands
            .send(add_command(None, "https://example.com/3"))
            .expect("add 3");
        wait_until(|| fake.started.load(Ordering::SeqCst) == 3).await;
        let _ = tx3.send(Ok(PathBuf::from("three.bin")));
        wait_until(|| fake.active.load(Ordering::SeqCst) == 0).await;
    }

    #[tokio::test]
    async fn failure_retry_remove_and_invalid_transitions() {
        let fake = Arc::new(FakeEngine::new());
        let (tx, rx) = oneshot::channel();
        fake.push(FakePlan::Wait(rx));
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        handle
            .commands
            .send(add_command(None, "https://example.com/v"))
            .expect("add");
        let Event::Added(task) =
            wait_event(&mut handle.events, |ev| matches!(ev, Event::Added(_))).await
        else {
            unreachable!()
        };
        let id = task.id;
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Downloading))
        })
        .await;
        let _ = tx.send(Err(TaskError::new(ErrorCode::Network, "dropped")));
        let failed = wait_event(&mut handle.events, |ev| matches!(ev, Event::Failed(..))).await;
        let Event::Failed(failed_id, err) = failed else {
            unreachable!()
        };
        assert_eq!(failed_id, id);
        assert_eq!(err.code, ErrorCode::Network);

        // Remove while Failed is allowed; test Retry first on another failed task.
        let (tx2, rx2) = oneshot::channel();
        fake.push(FakePlan::Wait(rx2));
        handle
            .commands
            .send(add_command(None, "https://example.com/w"))
            .expect("add 2");
        let Event::Added(task2) = wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::Added(t) if t.id != id),
        )
        .await
        else {
            unreachable!()
        };
        wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::StatusChanged(t, Status::Downloading) if *t == task2.id),
        )
        .await;
        let _ = tx2.send(Err(TaskError::new(ErrorCode::Io, "disk full")));
        wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::Failed(t, _) if *t == task2.id),
        )
        .await;

        // Invalid: Retry on a completed/failed? first cancel pause of completed is ignored.
        fake.push(FakePlan::ImmediateOk(PathBuf::from("retried.bin")));
        handle
            .commands
            .send(Command::Retry(task2.id))
            .expect("retry");
        wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::StatusChanged(t, Status::Queued) if *t == task2.id),
        )
        .await;
        wait_event(
            &mut handle.events,
            |ev| matches!(ev, Event::StatusChanged(t, Status::Completed) if *t == task2.id),
        )
        .await;

        // Invalid commands on a completed task must not emit anything.
        handle
            .commands
            .send(Command::Pause(task2.id))
            .expect("pause");
        handle
            .commands
            .send(Command::Cancel(task2.id))
            .expect("cancel");
        handle
            .commands
            .send(Command::Retry(task2.id))
            .expect("retry again");
        handle
            .commands
            .send(Command::Remove(id))
            .expect("remove failed");
        let removed = wait_event(&mut handle.events, |ev| matches!(ev, Event::Removed(_))).await;
        assert_eq!(removed, Event::Removed(id));
    }

    #[tokio::test]
    async fn startup_recovers_interrupted_tasks_and_snapshots() {
        let dir = temp_path("recover");
        let db_path = dir.join("jalb.db");
        {
            let db = Database::open(&db_path).expect("open");
            let mut downloading = Task::new_queued(
                "https://example.com/a".into(),
                EngineKind::Http,
                Options::default(),
            );
            downloading.status = Status::Downloading;
            db.insert_task(&downloading).expect("insert");
            let mut paused = Task::new_queued(
                "https://example.com/b".into(),
                EngineKind::Ytdlp,
                Options::default(),
            );
            paused.status = Status::Paused;
            db.insert_task(&paused).expect("insert");
        }
        let db = Database::open(&db_path).expect("reopen");
        let fake = Arc::new(FakeEngine::new());
        let registry = Arc::new(EngineRegistry::new(
            fake.clone(),
            fake.clone(),
            fake.clone(),
        ));
        let tool_config = test_tool_config("recover");
        let mut handle =
            spawn_manager_with_tools(db, test_settings(), None, registry, false, tool_config);
        let snapshot = wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        let Event::Snapshot(tasks) = snapshot else {
            unreachable!()
        };
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].status, Status::Paused);
        assert_eq!(tasks[1].status, Status::Paused);
        assert_eq!(fake.started.load(Ordering::SeqCst), 0);
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settings_update_is_saved_and_normalized() {
        let fake = Arc::new(FakeEngine::new());
        let dir = temp_path("settings");
        let config_path = dir.join("config.toml");
        let mut handle = spawn(&fake, test_settings(), Some(config_path.clone()), true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        let requested = Settings {
            download_dir: "  /tmp/jalb-out  ".into(),
            max_concurrent: 0,
            speed_limit_kbps: 128,
            theme: "dark".into(),
            language: "ar".into(),
        };
        handle
            .commands
            .send(Command::UpdateSettings(requested))
            .expect("settings");
        let changed = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::SettingsChanged(_))
        })
        .await;
        let Event::SettingsChanged(saved) = changed else {
            unreachable!()
        };
        assert_eq!(saved.download_dir, "/tmp/jalb-out");
        assert_eq!(saved.max_concurrent, 1);
        assert_eq!(saved.language, "ar");
        assert_eq!(saved.theme, "dark");
        assert_eq!(Settings::load(&config_path), saved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn database_persists_completed_tasks() {
        let fake = Arc::new(FakeEngine::new());
        let dir = temp_path("persist");
        let db_path = dir.join("jalb.db");
        let completed_path = dir.join("saved.bin");
        fake.push(FakePlan::ImmediateOk(completed_path.clone()));
        let db = Database::open(&db_path).expect("open");
        let registry = Arc::new(EngineRegistry::new(
            fake.clone(),
            fake.clone(),
            fake.clone(),
        ));
        let tool_config = test_tool_config("persist");
        let mut handle =
            spawn_manager_with_tools(db, test_settings(), None, registry, true, tool_config);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        handle
            .commands
            .send(add_command(
                Some(EngineKind::Http),
                "https://example.com/saved.bin",
            ))
            .expect("add");
        wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::StatusChanged(_, Status::Completed))
        })
        .await;
        // Closing the command channel stops the manager and drops its DB handle.
        drop(handle.commands);
        let db = Database::open(&db_path).expect("reopen");
        let tasks = db.load_tasks().expect("load");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, Status::Completed);
        assert_eq!(
            tasks[0].output_path.as_deref(),
            Some(completed_path.as_path())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preview_reports_media_info() {
        let fake = Arc::new(FakeEngine::new());
        let info = MediaInfo {
            title: Some("Demo video".into()),
            duration_secs: Some(125),
            uploader: Some("Author".into()),
            ..Default::default()
        };
        fake.push_probe(FakeProbe::Immediate(Ok(info.clone())));
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        handle
            .commands
            .send(Command::Preview {
                request_id: 7,
                url: "https://example.com/watch?v=1".into(),
            })
            .expect("preview");
        let event = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewReady { .. } | Event::PreviewFailed { .. })
        })
        .await;
        assert_eq!(
            event,
            Event::PreviewReady {
                request_id: 7,
                info,
                thumbnail: None,
            }
        );
        assert_eq!(fake.probe_started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preview_rejects_invalid_url_and_reports_engine_errors() {
        let fake = Arc::new(FakeEngine::new());
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        handle
            .commands
            .send(Command::Preview {
                request_id: 1,
                url: "file:///etc/passwd".into(),
            })
            .expect("preview invalid");
        let failed = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewFailed { .. })
        })
        .await;
        let Event::PreviewFailed { request_id, error } = failed else {
            unreachable!()
        };
        assert_eq!(request_id, 1);
        assert_eq!(error.code, ErrorCode::InvalidUrl);
        assert_eq!(fake.probe_started.load(Ordering::SeqCst), 0);

        fake.push_probe(FakeProbe::Immediate(Err(TaskError::new(
            ErrorCode::Network,
            "offline",
        ))));
        handle
            .commands
            .send(Command::Preview {
                request_id: 2,
                url: "https://example.com/watch?v=2".into(),
            })
            .expect("preview failing");
        let failed = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewFailed { .. })
        })
        .await;
        let Event::PreviewFailed { request_id, error } = failed else {
            unreachable!()
        };
        assert_eq!(request_id, 2);
        assert_eq!(error.code, ErrorCode::Network);
    }

    #[tokio::test]
    async fn preview_cancel_and_supersede_ignore_stale_results() {
        let fake = Arc::new(FakeEngine::new());
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let (tx3, rx3) = oneshot::channel();
        fake.push_probe(FakeProbe::Wait(rx1));
        fake.push_probe(FakeProbe::Wait(rx2));
        fake.push_probe(FakeProbe::Wait(rx3));
        fake.push_probe(FakeProbe::Immediate(Ok(MediaInfo {
            title: Some("fresh".into()),
            ..Default::default()
        })));
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;

        // A cancelled request must not report a result.
        handle
            .commands
            .send(Command::Preview {
                request_id: 1,
                url: "https://example.com/one".into(),
            })
            .expect("preview 1");
        wait_until(|| fake.probe_started.load(Ordering::SeqCst) == 1).await;
        handle
            .commands
            .send(Command::CancelPreview { request_id: 1 })
            .expect("cancel preview");
        wait_until(|| fake.probe_cancelled.load(Ordering::SeqCst) == 1).await;
        let _ = tx1.send(Ok(MediaInfo {
            title: Some("late".into()),
            ..Default::default()
        }));

        // A manually completed request still reports normally.
        let info2 = MediaInfo {
            title: Some("second".into()),
            ..Default::default()
        };
        handle
            .commands
            .send(Command::Preview {
                request_id: 2,
                url: "https://example.com/two".into(),
            })
            .expect("preview 2");
        wait_until(|| fake.probe_started.load(Ordering::SeqCst) == 2).await;
        let _ = tx2.send(Ok(info2.clone()));
        let event = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewReady { .. } | Event::PreviewFailed { .. })
        })
        .await;
        assert_eq!(
            event,
            Event::PreviewReady {
                request_id: 2,
                info: info2,
                thumbnail: None,
            }
        );

        // A newer request supersedes the running one.
        handle
            .commands
            .send(Command::Preview {
                request_id: 3,
                url: "https://example.com/three".into(),
            })
            .expect("preview 3");
        wait_until(|| fake.probe_started.load(Ordering::SeqCst) == 3).await;
        handle
            .commands
            .send(Command::Preview {
                request_id: 4,
                url: "https://example.com/four".into(),
            })
            .expect("preview 4");
        let event = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewReady { .. } | Event::PreviewFailed { .. })
        })
        .await;
        let Event::PreviewReady {
            request_id, info, ..
        } = event
        else {
            panic!("expected PreviewReady, got {event:?}");
        };
        assert_eq!(request_id, 4);
        assert_eq!(info.title.as_deref(), Some("fresh"));
        wait_until(|| fake.probe_cancelled.load(Ordering::SeqCst) == 2).await;
        let _ = tx3.send(Ok(MediaInfo {
            title: Some("stale".into()),
            ..Default::default()
        }));
    }

    fn spawn_thumbnail_server() -> String {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let (status, content_type, body, declared_len): (&str, &str, &[u8], usize) =
                    match path {
                        "/ok.png" => ("200 OK", "image/png", b"PNG!DATA", 8),
                        "/page.html" => ("200 OK", "text/html", b"<html>", 6),
                        "/big.png" => ("200 OK", "image/png", b"", MAX_THUMBNAIL_BYTES + 1),
                        _ => ("404 Not Found", "text/plain", b"no", 2),
                    };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn thumbnail_download_is_validated_and_preview_uses_it() {
        let base = spawn_thumbnail_server();
        let dir = temp_path("thumb");
        let client = reqwest::Client::builder()
            .timeout(THUMBNAIL_TIMEOUT)
            .build()
            .expect("client");
        let cancel = CancellationToken::new();
        let url = |path: &str| Url::parse(&format!("{base}{path}")).expect("url");

        let ok = download_thumbnail(&client, url("/ok.png"), 1, &cancel, &dir)
            .await
            .expect("image preview");
        assert_eq!(
            ok.file_name().and_then(|name| name.to_str()),
            Some("preview-1.png")
        );
        assert_eq!(std::fs::read(&ok).expect("read"), b"PNG!DATA");

        let html = download_thumbnail(&client, url("/page.html"), 2, &cancel, &dir).await;
        assert_eq!(html.expect_err("html").code, ErrorCode::Unsupported);

        let big = download_thumbnail(&client, url("/big.png"), 3, &cancel, &dir).await;
        assert_eq!(big.expect_err("big").code, ErrorCode::Io);

        let missing = download_thumbnail(&client, url("/missing.png"), 4, &cancel, &dir).await;
        assert_eq!(missing.expect_err("missing").code, ErrorCode::Network);

        // End to end: a preview downloads its thumbnail to a local cache file.
        let fake = Arc::new(FakeEngine::new());
        let info = MediaInfo {
            title: Some("With thumb".into()),
            thumbnail: Some(format!("{base}/ok.png")),
            ..Default::default()
        };
        fake.push_probe(FakeProbe::Immediate(Ok(info.clone())));
        let mut handle = spawn(&fake, test_settings(), None, true);
        wait_event(&mut handle.events, |ev| matches!(ev, Event::Snapshot(_))).await;
        handle
            .commands
            .send(Command::Preview {
                request_id: 9,
                url: "https://example.com/watch?v=thumb".into(),
            })
            .expect("preview with thumb");
        let event = wait_event(&mut handle.events, |ev| {
            matches!(ev, Event::PreviewReady { .. } | Event::PreviewFailed { .. })
        })
        .await;
        let Event::PreviewReady {
            request_id,
            info: got,
            thumbnail,
        } = event
        else {
            panic!("expected PreviewReady, got {event:?}");
        };
        assert_eq!(request_id, 9);
        assert_eq!(got, info);
        let thumbnail = thumbnail.expect("thumbnail cache path");
        assert!(thumbnail.exists(), "thumbnail should be cached locally");
        assert_eq!(std::fs::read(&thumbnail).expect("read"), b"PNG!DATA");
        // Closing the UI channel cleans up cached preview files.
        drop(handle.commands);
        wait_until(|| !thumbnail.exists()).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    use sha2::{Digest, Sha256};

    fn sha256_hex(payload: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(payload);
        let digest = hasher.finalize();
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    struct ToolReleaseServer {
        base: String,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ToolReleaseServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_tool_release_server<F>(handler: F) -> ToolReleaseServer
    where
        F: Fn(&str, &mut std::net::TcpStream) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler = Arc::new(handler);
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let handler = handler.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 1024];
                            loop {
                                match std::io::Read::read(&mut stream, &mut tmp) {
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
                            let head = String::from_utf8_lossy(&buf);
                            let path = head
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            handler(path, &mut stream);
                            let _ = std::io::Write::flush(&mut stream);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        ToolReleaseServer {
            base: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }

    fn write_http(stream: &mut std::net::TcpStream, content_type: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = std::io::Write::write_all(stream, head.as_bytes());
        let _ = std::io::Write::write_all(stream, body);
    }

    fn release_body(tag: &str, asset_name: &str, asset_url: &str, hash: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag,
            "assets": [{
                "name": asset_name,
                "browser_download_url": asset_url,
                "digest": format!("sha256:{hash}"),
            }],
        }))
        .expect("json")
    }

    fn spawn_tool_server(
        yt_payload: Vec<u8>,
        yt_hash: String,
        gallery_payload: Vec<u8>,
        gallery_hash: String,
    ) -> ToolReleaseServer {
        let yt_asset = update::asset_name(ToolKind::YtDlp)
            .expect("yt asset")
            .to_string();
        let gallery_asset = update::asset_name(ToolKind::GalleryDl)
            .expect("gallery asset")
            .to_string();
        let base_holder = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_holder.clone();
        let server = spawn_tool_release_server(move |path, stream| {
            let base = base_for_handler.lock().unwrap().clone();
            if path == "/yt-dlp" {
                let url = format!("{base}/{yt_asset}");
                write_http(
                    stream,
                    "application/json",
                    &release_body("v2.0.0", &yt_asset, &url, &yt_hash),
                );
            } else if path == "/gallery-dl" {
                let url = format!("{base}/{gallery_asset}");
                write_http(
                    stream,
                    "application/json",
                    &release_body("v3.0.0", &gallery_asset, &url, &gallery_hash),
                );
            } else if path == format!("/{yt_asset}") {
                write_http(stream, "application/octet-stream", &yt_payload);
            } else if path == format!("/{gallery_asset}") {
                write_http(stream, "application/octet-stream", &gallery_payload);
            } else {
                write_http(stream, "text/plain", b"not found");
            }
        });
        *base_holder.lock().unwrap() = server.base.clone();
        server
    }

    async fn wait_tools_status(
        events: &mut EventReceiver,
        mut predicate: impl FnMut(&ToolStatus) -> bool,
    ) -> ToolStatus {
        let wait = async {
            loop {
                match events.recv().await {
                    Some(Event::ToolsUpdated(status)) if predicate(&status) => return status,
                    Some(_) => continue,
                    None => panic!("event channel closed"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("timed out waiting for tools status")
    }

    fn spawn_with_tools_server(
        server: &ToolReleaseServer,
        tools_dir: &Path,
        cache_dir: &Path,
        auto_install: bool,
    ) -> ManagerHandle {
        let fake = Arc::new(FakeEngine::new());
        let registry = Arc::new(EngineRegistry::new(
            fake.clone(),
            fake.clone(),
            fake.clone(),
        ));
        let db = Database::open_in_memory().expect("db");
        let mut config = ToolConfig::test(tools_dir.to_path_buf(), cache_dir.to_path_buf());
        config.auto_install = auto_install;
        config.sources = crate::tools::update::ToolSources::for_test(&server.base);
        spawn_manager_with_tools(db, test_settings(), None, registry, false, config)
    }

    fn temp_tool_names(dir: &Path, target: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read tools dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path != target)
            .map(|path| path.display().to_string())
            .collect()
    }

    #[tokio::test]
    async fn tools_auto_install_missing_from_official_release() {
        let yt_payload = b"yt-dlp-new".to_vec();
        let gallery_payload = b"gallery-dl-new".to_vec();
        let server = spawn_tool_server(
            yt_payload.clone(),
            sha256_hex(&yt_payload),
            gallery_payload.clone(),
            sha256_hex(&gallery_payload),
        );
        let dir = temp_path("tool-auto");
        let tools_dir = dir.join("tools");
        let mut handle = spawn_with_tools_server(&server, &tools_dir, &dir.join("cache"), true);
        let status = wait_tools_status(&mut handle.events, |status| {
            status.ffmpeg.state != ToolState::Detecting
                && status.yt_dlp.state == ToolState::Ready
                && status.gallery_dl.state == ToolState::Ready
        })
        .await;
        assert_eq!(status.ffmpeg.state, ToolState::Missing);
        assert_eq!(status.yt_dlp.version.as_deref(), Some("2.0.0"));
        assert_eq!(status.gallery_dl.version.as_deref(), Some("3.0.0"));
        let yt_path = tools_dir.join(ToolKind::YtDlp.binary_name());
        let gallery_path = tools_dir.join(ToolKind::GalleryDl.binary_name());
        assert_eq!(status.yt_dlp.path.as_deref(), Some(yt_path.as_path()));
        assert_eq!(
            status.gallery_dl.path.as_deref(),
            Some(gallery_path.as_path())
        );
        assert_eq!(std::fs::read(&yt_path).expect("yt installed"), yt_payload);
        assert_eq!(
            std::fs::read(&gallery_path).expect("gallery installed"),
            gallery_payload
        );
        assert!(
            temp_tool_names(&tools_dir, &yt_path)
                .iter()
                .all(|name| name.ends_with(ToolKind::GalleryDl.binary_name()))
        );
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_tool_update_replaces_old_binary() {
        let old = b"old-binary".to_vec();
        let new_payload = b"yt-dlp-new".to_vec();
        let gallery_payload = b"gallery-dl-new".to_vec();
        let server = spawn_tool_server(
            new_payload.clone(),
            sha256_hex(&new_payload),
            gallery_payload.clone(),
            sha256_hex(&gallery_payload),
        );
        let dir = temp_path("tool-update");
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&tools_dir).expect("tools dir");
        let target = tools_dir.join(ToolKind::YtDlp.binary_name());
        std::fs::write(&target, &old).expect("write old");
        let mut handle = spawn_with_tools_server(&server, &tools_dir, &dir.join("cache"), false);
        wait_tools_status(&mut handle.events, |status| {
            status.ffmpeg.state != ToolState::Detecting
                && status.yt_dlp.state == ToolState::Ready
                && status.gallery_dl.state != ToolState::Detecting
        })
        .await;
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::YtDlp))
            .expect("update command");
        let status = wait_tools_status(&mut handle.events, |status| {
            status.yt_dlp.state == ToolState::Ready
                && status.yt_dlp.version.as_deref() == Some("2.0.0")
        })
        .await;
        assert_eq!(status.yt_dlp.path.as_deref(), Some(target.as_path()));
        assert_eq!(std::fs::read(&target).expect("new installed"), new_payload);
        assert!(
            temp_tool_names(&tools_dir, &target)
                .iter()
                .all(|name| name.ends_with(ToolKind::GalleryDl.binary_name()))
        );
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_update_keeps_old_tool_and_reports_checksum_error() {
        let old = b"old-binary".to_vec();
        let new_payload = b"tampered-binary".to_vec();
        let gallery_payload = b"gallery-dl-new".to_vec();
        let server = spawn_tool_server(
            new_payload,
            sha256_hex(b"different-payload"),
            gallery_payload.clone(),
            sha256_hex(&gallery_payload),
        );
        let dir = temp_path("tool-bad-hash");
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&tools_dir).expect("tools dir");
        let target = tools_dir.join(ToolKind::YtDlp.binary_name());
        std::fs::write(&target, &old).expect("write old");
        let mut handle = spawn_with_tools_server(&server, &tools_dir, &dir.join("cache"), false);
        wait_tools_status(&mut handle.events, |status| {
            status.ffmpeg.state != ToolState::Detecting
                && status.yt_dlp.state == ToolState::Ready
                && status.gallery_dl.state != ToolState::Detecting
        })
        .await;
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::YtDlp))
            .expect("update command");
        let status = wait_tools_status(&mut handle.events, |status| {
            matches!(&status.yt_dlp.state, ToolState::Failed(error) if error.code == ErrorCode::ToolChecksum)
        })
        .await;
        assert_eq!(status.yt_dlp.path.as_deref(), Some(target.as_path()));
        assert_eq!(std::fs::read(&target).expect("old intact"), old);
        assert!(
            temp_tool_names(&tools_dir, &target)
                .iter()
                .all(|name| name.ends_with(ToolKind::GalleryDl.binary_name()))
        );
        // Retrying is allowed and produces a fresh attempt.
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::YtDlp))
            .expect("retry command");
        wait_tools_status(&mut handle.events, |status| {
            matches!(status.yt_dlp.state, ToolState::Checking)
        })
        .await;
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn one_tool_can_fail_while_the_other_installs() {
        let old_gallery = b"old-gallery".to_vec();
        let yt_payload = b"yt-dlp-new".to_vec();
        let bad_gallery = b"bad-gallery".to_vec();
        let server = spawn_tool_server(
            yt_payload.clone(),
            sha256_hex(&yt_payload),
            bad_gallery,
            sha256_hex(b"unrelated"),
        );
        let dir = temp_path("tool-partial");
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&tools_dir).expect("tools dir");
        let gallery_target = tools_dir.join(ToolKind::GalleryDl.binary_name());
        std::fs::write(&gallery_target, &old_gallery).expect("write old gallery");
        let mut handle = spawn_with_tools_server(&server, &tools_dir, &dir.join("cache"), false);
        wait_tools_status(&mut handle.events, |status| {
            status.ffmpeg.state != ToolState::Detecting
                && status.yt_dlp.state != ToolState::Detecting
                && status.gallery_dl.state == ToolState::Ready
        })
        .await;
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::YtDlp))
            .expect("update yt");
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::GalleryDl))
            .expect("update gallery");
        let status = wait_tools_status(&mut handle.events, |status| {
            status.yt_dlp.state == ToolState::Ready
                && status.yt_dlp.version.as_deref() == Some("2.0.0")
                && matches!(&status.gallery_dl.state, ToolState::Failed(error) if error.code == ErrorCode::ToolChecksum)
        })
        .await;
        let yt_target = tools_dir.join(ToolKind::YtDlp.binary_name());
        assert_eq!(status.yt_dlp.path.as_deref(), Some(yt_target.as_path()));
        assert_eq!(std::fs::read(&yt_target).expect("yt installed"), yt_payload);
        assert_eq!(
            std::fs::read(&gallery_target).expect("gallery intact"),
            old_gallery
        );
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_tool_update_cleans_temp_file_and_restores_ready() {
        let old = b"old-binary".to_vec();
        let yt_asset = update::asset_name(ToolKind::YtDlp)
            .expect("yt asset")
            .to_string();
        let yt_asset_server = yt_asset.clone();
        let base_holder = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_holder.clone();
        let server = spawn_tool_release_server(move |path, stream| {
            let base = base_for_handler.lock().unwrap().clone();
            if path == "/yt-dlp" {
                let url = format!("{base}/{yt_asset_server}");
                let body = release_body("v2.0.0", &yt_asset_server, &url, &"a".repeat(64));
                write_http(stream, "application/json", &body);
            } else if path == format!("/{yt_asset_server}") {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                if std::io::Write::write_all(stream, head.as_bytes()).is_err() {
                    return;
                }
                let chunk = [3u8; 4096];
                for _ in 0..256 {
                    if std::io::Write::write_all(stream, &chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                write_http(stream, "text/plain", b"not found");
            }
        });
        *base_holder.lock().unwrap() = server.base.clone();
        let dir = temp_path("tool-cancel");
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&tools_dir).expect("tools dir");
        let target = tools_dir.join(ToolKind::YtDlp.binary_name());
        std::fs::write(&target, &old).expect("write old");
        let mut handle = spawn_with_tools_server(&server, &tools_dir, &dir.join("cache"), false);
        wait_tools_status(&mut handle.events, |status| {
            status.ffmpeg.state != ToolState::Detecting
                && status.yt_dlp.state == ToolState::Ready
                && status.gallery_dl.state != ToolState::Detecting
        })
        .await;
        handle
            .commands
            .send(Command::UpdateTool(ToolKind::YtDlp))
            .expect("update command");
        wait_tools_status(&mut handle.events, |status| {
            matches!(
                status.yt_dlp.state,
                ToolState::Downloading { done_bytes, .. } if done_bytes > 0
            )
        })
        .await;
        handle
            .commands
            .send(Command::CancelTool(ToolKind::YtDlp))
            .expect("cancel command");
        let status = wait_tools_status(&mut handle.events, |status| {
            status.yt_dlp.state == ToolState::Ready
        })
        .await;
        assert_eq!(status.yt_dlp.path.as_deref(), Some(target.as_path()));
        assert_eq!(std::fs::read(&target).expect("old intact"), old);
        assert!(
            temp_tool_names(&tools_dir, &target)
                .iter()
                .all(|name| name.ends_with(ToolKind::GalleryDl.binary_name()))
        );
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
