//! Main window view: top bar, filters, download cards and settings.
//!
//! This module only renders state and sends [`Command`]s. It never touches
//! the filesystem, the database or an engine directly.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    AnyElement, AppContext, Context, Entity, FontWeight, ImageSource, IntoElement, ObjectFit,
    ParentElement, PathPromptOptions, Render, SharedString, Styled, StyledImage, Subscription,
    Task as GpuiTask, Window, WindowAppearance, div, img, px,
};
use gpui_base::{LayoutDirection, LogicalStyledExt};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::progress::Progress;
use gpui_component::scroll::ScrollableElement;
use gpui_component::spinner::Spinner;
use gpui_component::{ActiveTheme, Disableable, Icon, Selectable, Sizable, h_flex, v_flex};
use gpui_kit_assets::IconName;
use rust_i18n::t;

use jalb::core::{
    Command, CommandSender, ErrorCode, Event, EventReceiver, MediaInfo, Options, Status,
    Task as DownloadTask, TaskId, parse_http_url,
};
use jalb::storage::{MAX_CONCURRENT_LIMIT, SUPPORTED_LANGUAGES, SUPPORTED_THEMES, Settings};
use jalb::tools::{ToolInfo, ToolKind, ToolState, ToolStatus};

use super::theme;

/// Sidebar filter over the task list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Active,
    Completed,
    Failed,
}

impl Filter {
    const ALL: [Filter; 4] = [
        Filter::All,
        Filter::Active,
        Filter::Completed,
        Filter::Failed,
    ];

    fn key(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::Active => "active",
            Filter::Completed => "completed",
            Filter::Failed => "failed",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Filter::All => IconName::Inbox,
            Filter::Active => IconName::ArrowDownToLine,
            Filter::Completed => IconName::CircleCheck,
            Filter::Failed => IconName::CircleAlert,
        }
    }

    /// Whether a task with `status` belongs to this filter.
    ///
    /// `Cancelled` tasks are only listed under `All`.
    fn matches(self, status: Status) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => !matches!(
                status,
                Status::Completed | Status::Failed | Status::Cancelled
            ),
            Filter::Completed => status == Status::Completed,
            Filter::Failed => status == Status::Failed,
        }
    }
}

/// One quality choice offered by a URL preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualityChoice {
    Best,
    Height(u32),
}

impl QualityChoice {
    fn label(self) -> String {
        match self {
            QualityChoice::Best => t!("preview.quality_best").to_string(),
            QualityChoice::Height(height) => format!("{height}p"),
        }
    }

    fn height(self) -> Option<u32> {
        match self {
            QualityChoice::Best => None,
            QualityChoice::Height(height) => Some(height),
        }
    }
}

/// Options selected for the next download added from the preview panel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AddOptions {
    /// Selected video height in pixels; `None` keeps the best available format.
    quality: Option<u32>,
    audio_only: bool,
    subtitles: bool,
    playlist: bool,
}

impl AddOptions {
    fn to_core(&self) -> Options {
        Options {
            quality: if self.audio_only {
                None
            } else {
                self.quality.map(|height| format!("{height}p"))
            },
            audio_only: self.audio_only,
            subtitles: self.subtitles,
            playlist: self.playlist,
            ..Options::default()
        }
    }
}

/// View state of the URL preview panel.
#[derive(Debug, Clone, PartialEq)]
enum PreviewState {
    Idle,
    Loading {
        request_id: u64,
        url: String,
    },
    Ready {
        request_id: u64,
        url: String,
        info: MediaInfo,
        thumbnail: Option<PathBuf>,
    },
    Failed {
        request_id: u64,
        url: String,
        error: ErrorCode,
    },
}

impl PreviewState {
    fn loading_id(&self) -> Option<u64> {
        match self {
            PreviewState::Loading { request_id, .. } => Some(*request_id),
            _ => None,
        }
    }

    fn url(&self) -> Option<&str> {
        match self {
            PreviewState::Idle => None,
            PreviewState::Loading { url, .. }
            | PreviewState::Ready { url, .. }
            | PreviewState::Failed { url, .. } => Some(url),
        }
    }

    fn is_loading_for(&self, url: &str) -> bool {
        matches!(self, PreviewState::Loading { url: current, .. } if current == url)
    }

    fn is_addable_for(&self, url: &str) -> bool {
        matches!(
            self,
            PreviewState::Ready { url: current, .. }
                | PreviewState::Failed { url: current, .. }
                if current == url
        )
    }

    fn begin(&mut self, request_id: u64, url: String) {
        *self = PreviewState::Loading { request_id, url };
    }

    fn apply_ready(
        &mut self,
        request_id: u64,
        info: MediaInfo,
        thumbnail: Option<PathBuf>,
    ) -> bool {
        match self {
            PreviewState::Loading {
                request_id: current,
                url,
            } if *current == request_id => {
                let url = url.clone();
                *self = PreviewState::Ready {
                    request_id,
                    url,
                    info,
                    thumbnail,
                };
                true
            }
            _ => false,
        }
    }

    fn apply_failed(&mut self, request_id: u64, error: ErrorCode) -> bool {
        match self {
            PreviewState::Loading {
                request_id: current,
                url,
            } if *current == request_id => {
                let url = url.clone();
                *self = PreviewState::Failed {
                    request_id,
                    url,
                    error,
                };
                true
            }
            _ => false,
        }
    }

    /// Returns the in-flight request id, if any, and closes the panel.
    fn dismiss(&mut self) -> Option<u64> {
        let loading = self.loading_id();
        *self = PreviewState::Idle;
        loading
    }
}

/// The application's single main window view.
pub struct MainWindow {
    commands: CommandSender,
    tasks: Vec<DownloadTask>,
    settings: Settings,
    appearance: WindowAppearance,
    filter: Filter,
    url_input: Entity<InputState>,
    url_error: Option<ErrorCode>,
    preview: PreviewState,
    next_preview_id: u64,
    add_options: AddOptions,
    pending_cancel: Option<TaskId>,
    settings_open: bool,
    folder_input: Entity<InputState>,
    speed_input: Entity<InputState>,
    speed_error: bool,
    tools: ToolStatus,
    _subscriptions: Vec<Subscription>,
    _event_task: GpuiTask<()>,
}

impl MainWindow {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        commands: CommandSender,
        mut events: EventReceiver,
        settings: Settings,
    ) -> Self {
        let settings = settings.normalized();
        let appearance = window.appearance();
        rust_i18n::set_locale(&settings.language);
        LayoutDirection::from_locale(&settings.language).set_global(cx);
        theme::apply(cx, &settings.theme, appearance);

        let url_placeholder = t!("url.placeholder").to_string();
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(url_placeholder)
                .clean_on_escape()
                .submit_on_enter(true)
        });

        let folder_placeholder = t!("settings.download_dir_placeholder").to_string();
        let folder_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(folder_placeholder)
                .clean_on_escape()
                .submit_on_enter(true)
        });
        let folder_value = settings.download_dir.clone();
        folder_input.update(cx, |state, cx| {
            state.set_value(folder_value, window, cx);
        });

        let speed_placeholder = t!("settings.speed_unlimited").to_string();
        let speed_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(speed_placeholder)
                .clean_on_escape()
                .submit_on_enter(true)
        });
        let speed_value = speed_text(settings.speed_limit_kbps);
        speed_input.update(cx, |state, cx| {
            state.set_value(speed_value, window, cx);
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &url_input,
            window,
            |this, _state, event, window, cx| match event {
                InputEvent::PressEnter { .. } => this.submit_url(window, cx),
                InputEvent::Change => {
                    if this.url_error.take().is_some() {
                        cx.notify();
                    }
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &folder_input,
            window,
            |this, _state, event, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_folder(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &speed_input,
            window,
            |this, _state, event, _window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => this.apply_speed(cx),
                InputEvent::Change if this.speed_error => {
                    this.speed_error = false;
                    cx.notify();
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            let appearance = window.appearance();
            if this.appearance != appearance {
                this.appearance = appearance;
                if this.settings.theme == "system" {
                    theme::apply(cx, &this.settings.theme, appearance);
                    cx.notify();
                }
            }
        }));

        let event_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.recv().await {
                let handled = this.update_in(cx, |this, window, cx| {
                    this.apply_event(event, window, cx);
                    cx.notify();
                });
                if handled.is_err() {
                    break;
                }
            }
        });

        Self {
            commands,
            tasks: Vec::new(),
            settings,
            appearance,
            filter: Filter::All,
            url_input,
            url_error: None,
            preview: PreviewState::Idle,
            next_preview_id: 1,
            add_options: AddOptions::default(),
            pending_cancel: None,
            settings_open: false,
            folder_input,
            speed_input,
            speed_error: false,
            tools: ToolStatus::default(),
            _subscriptions: subscriptions,
            _event_task: event_task,
        }
    }

    /// Applies one manager event to the view state.
    fn apply_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Snapshot(tasks) => {
                self.tasks = tasks;
                self.sort_tasks();
                self.reconcile_pending_cancel();
            }
            Event::Added(task) | Event::Updated(task) => {
                self.upsert_task(task);
                self.reconcile_pending_cancel();
            }
            Event::StatusChanged(id, status) => {
                if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                    task.status = status;
                }
                self.reconcile_pending_cancel();
            }
            Event::Progress(id, progress) => {
                if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                    task.progress = progress;
                }
            }
            Event::Failed(id, error) => {
                if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                    task.error = Some(error);
                }
                self.reconcile_pending_cancel();
            }
            Event::Removed(id) => {
                self.tasks.retain(|task| task.id != id);
                self.reconcile_pending_cancel();
            }
            Event::SettingsChanged(settings) => self.apply_settings(settings, window, cx),
            Event::PreviewReady {
                request_id,
                info,
                thumbnail,
            } => {
                if self.preview.apply_ready(request_id, info, thumbnail) {
                    self.add_options.quality = None;
                }
            }
            Event::PreviewFailed { request_id, error } => {
                self.preview.apply_failed(request_id, error.code);
            }
            Event::ToolsUpdated(tools) => {
                self.tools = tools;
            }
        }
    }

    fn upsert_task(&mut self, task: DownloadTask) {
        if let Some(existing) = self.tasks.iter_mut().find(|item| item.id == task.id) {
            *existing = task;
        } else {
            self.tasks.push(task);
        }
        self.sort_tasks();
    }

    /// Newest tasks first, with the id as a tie breaker.
    fn sort_tasks(&mut self) {
        self.tasks.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
    }

    /// Drops a pending cancel confirmation once the task can no longer delete
    /// a partial file (it left the active or paused state, or it is gone).
    fn reconcile_pending_cancel(&mut self) {
        let Some(id) = self.pending_cancel else {
            return;
        };
        let still_deletable = self.tasks.iter().any(|task| {
            task.id == id && (task.status == Status::Paused || task.status.is_active())
        });
        if !still_deletable {
            self.pending_cancel = None;
        }
    }

    /// Applies settings echoed by the manager, which is the single source of
    /// truth for persisted preferences.
    fn apply_settings(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        let settings = settings.normalized();
        let previous = std::mem::replace(&mut self.settings, settings.clone());

        if previous.language != settings.language {
            rust_i18n::set_locale(&settings.language);
            LayoutDirection::from_locale(&settings.language).set_global(cx);
            let url_placeholder = t!("url.placeholder").to_string();
            self.url_input.update(cx, |state, cx| {
                state.set_placeholder(url_placeholder, window, cx);
            });
            let folder_placeholder = t!("settings.download_dir_placeholder").to_string();
            self.folder_input.update(cx, |state, cx| {
                state.set_placeholder(folder_placeholder, window, cx);
            });
            let speed_placeholder = t!("settings.speed_unlimited").to_string();
            self.speed_input.update(cx, |state, cx| {
                state.set_placeholder(speed_placeholder, window, cx);
            });
        }
        if previous.theme != settings.theme {
            theme::apply(cx, &settings.theme, self.appearance);
        }
        if previous.download_dir != settings.download_dir {
            let folder = settings.download_dir.clone();
            self.folder_input
                .update(cx, |state, cx| state.set_value(folder, window, cx));
        }
        if previous.speed_limit_kbps != settings.speed_limit_kbps {
            let speed = speed_text(settings.speed_limit_kbps);
            self.speed_input
                .update(cx, |state, cx| state.set_value(speed, window, cx));
            self.speed_error = false;
        }
        cx.notify();
    }

    fn send_command(&mut self, command: Command, cx: &mut Context<Self>) {
        let _ = self.commands.send(command);
        cx.notify();
    }

    /// Sends a settings change; the manager persists it and echoes
    /// `Event::SettingsChanged` when it is applied.
    fn update_settings(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let mut next = self.settings.clone();
        change(&mut next);
        let _ = self.commands.send(Command::UpdateSettings(next));
        cx.notify();
    }

    /// Validates the URL field and either starts a preview, keeps waiting for
    /// the current preview, or adds the previewed URL with the selected options.
    fn submit_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.url_input.read(cx).value();
        let trimmed = raw.trim().to_string();
        if let Err(error) = parse_http_url(&trimmed) {
            self.url_error = Some(error.code);
            cx.notify();
            return;
        }
        if self.preview.is_loading_for(&trimmed) {
            return;
        }
        if self.preview.is_addable_for(&trimmed) {
            self.add_previewed_url(window, cx);
            return;
        }
        self.begin_preview(trimmed, cx);
    }

    fn begin_preview(&mut self, url: String, cx: &mut Context<Self>) {
        if let Some(previous) = self.preview.loading_id() {
            let _ = self.commands.send(Command::CancelPreview {
                request_id: previous,
            });
        }
        let request_id = self.next_preview_id.max(1);
        self.next_preview_id = request_id.wrapping_add(1);
        self.url_error = None;
        self.add_options.quality = None;
        self.preview.begin(request_id, url.clone());
        if self
            .commands
            .send(Command::Preview { request_id, url })
            .is_err()
        {
            self.preview.apply_failed(request_id, ErrorCode::Unknown);
        }
        cx.notify();
    }

    fn retry_preview(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self.preview.url().map(str::to_string) else {
            return;
        };
        self.begin_preview(url, cx);
    }

    fn dismiss_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(request_id) = self.preview.dismiss() {
            let _ = self.commands.send(Command::CancelPreview { request_id });
        }
        self.add_options.quality = None;
        cx.notify();
    }

    fn add_previewed_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = self.preview.url().map(str::to_string) else {
            return;
        };
        if self
            .commands
            .send(Command::Add {
                url: url.clone(),
                options: self.add_options.to_core(),
            })
            .is_err()
        {
            self.url_error = Some(ErrorCode::Unknown);
            cx.notify();
            return;
        }
        self.preview = PreviewState::Idle;
        self.add_options.quality = None;
        self.url_error = None;
        let current = self.url_input.read(cx).value().trim().to_string();
        if current == url {
            self.url_input
                .update(cx, |state, cx| state.clean(window, cx));
        }
        cx.notify();
    }

    fn select_quality(&mut self, height: Option<u32>, cx: &mut Context<Self>) {
        if self.add_options.audio_only {
            return;
        }
        if self.add_options.quality != height {
            self.add_options.quality = height;
            cx.notify();
        }
    }

    fn set_audio_only(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.add_options.audio_only = enabled;
        if enabled {
            self.add_options.quality = None;
        }
        cx.notify();
    }

    fn set_subtitles(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.add_options.subtitles = enabled;
        cx.notify();
    }

    fn set_playlist(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.add_options.playlist = enabled;
        cx.notify();
    }

    fn paste_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.url_input
                .update(cx, |state, cx| state.focus(window, cx));
            return;
        };
        let text = text.trim().to_string();
        self.url_input
            .update(cx, |state, cx| state.set_value(text, window, cx));
        self.url_input
            .update(cx, |state, cx| state.focus(window, cx));
        self.url_error = None;
        cx.notify();
    }

    fn on_cancel_click(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(status) = self
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.status)
        else {
            return;
        };
        if status == Status::Queued {
            self.pending_cancel = None;
            let _ = self.commands.send(Command::Cancel(id));
        } else {
            self.pending_cancel = Some(id);
        }
        cx.notify();
    }

    fn on_confirm_cancel(&mut self, id: TaskId, cx: &mut Context<Self>) {
        self.pending_cancel = None;
        self.send_command(Command::Cancel(id), cx);
    }

    fn keep_download(&mut self, cx: &mut Context<Self>) {
        self.pending_cancel = None;
        cx.notify();
    }

    fn select_language(&mut self, language: &'static str, cx: &mut Context<Self>) {
        if self.settings.language != language {
            self.update_settings(cx, |settings| {
                settings.language = language.to_string();
            });
        }
    }

    fn select_theme(&mut self, selected: &'static str, cx: &mut Context<Self>) {
        if self.settings.theme != selected {
            self.update_settings(cx, |settings| {
                settings.theme = selected.to_string();
            });
        }
    }

    fn apply_folder(&mut self, cx: &mut Context<Self>) {
        let value = self.folder_input.read(cx).value().trim().to_string();
        if value != self.settings.download_dir {
            self.update_settings(cx, |settings| {
                settings.download_dir = value;
            });
        }
    }

    fn browse_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = t!("settings.download_dir_prompt").to_string();
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let value = path.to_string_lossy().into_owned();
            let _ = this.update_in(cx, |this, window, cx| {
                this.folder_input.update(cx, |state, cx| {
                    state.set_value(value, window, cx);
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn adjust_concurrent(&mut self, delta: i32, cx: &mut Context<Self>) {
        let current = i64::from(self.settings.max_concurrent);
        let limit = i64::from(MAX_CONCURRENT_LIMIT);
        let next = (current + i64::from(delta)).clamp(1, limit) as u32;
        if next != self.settings.max_concurrent {
            self.update_settings(cx, |settings| {
                settings.max_concurrent = next;
            });
        }
    }

    fn apply_speed(&mut self, cx: &mut Context<Self>) {
        let raw = self.speed_input.read(cx).value().trim().to_string();
        let parsed = if raw.is_empty() {
            Ok(0)
        } else {
            raw.parse::<u32>()
        };
        match parsed {
            Ok(value) => {
                self.speed_error = false;
                if value != self.settings.speed_limit_kbps {
                    self.update_settings(cx, |settings| {
                        settings.speed_limit_kbps = value;
                    });
                } else {
                    cx.notify();
                }
            }
            Err(_) => {
                self.speed_error = true;
                cx.notify();
            }
        }
    }

    /// Icon-only action button with a tooltip and an accessibility label.
    fn icon_action(
        id: String,
        icon: IconName,
        label: String,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Button {
        Button::new(SharedString::from(id))
            .ghost()
            .icon(icon)
            .tooltip(label.clone())
            .accessibility_label(label)
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
    }

    fn tool_row(
        &self,
        info: &ToolInfo,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let kind = info.kind;
        let name = kind.id();
        let busy = matches!(
            info.state,
            ToolState::Checking | ToolState::Downloading { .. } | ToolState::Verifying
        );
        let (icon, label, color) = match &info.state {
            ToolState::Detecting | ToolState::Checking => (
                IconName::ArrowDownToLine,
                t!("settings.tool_checking").to_string(),
                theme::text_muted(theme),
            ),
            ToolState::Missing => (
                IconName::CircleAlert,
                t!("settings.tool_missing").to_string(),
                theme::error(theme),
            ),
            ToolState::Ready => (
                IconName::CircleCheck,
                t!("settings.tool_found").to_string(),
                theme.success,
            ),
            ToolState::UpToDate => (
                IconName::CircleCheck,
                t!("settings.tool_up_to_date").to_string(),
                theme.success,
            ),
            ToolState::Downloading { .. } => (
                IconName::ArrowDownToLine,
                t!("settings.tool_downloading").to_string(),
                theme::text_muted(theme),
            ),
            ToolState::Verifying => (
                IconName::CircleCheck,
                t!("settings.tool_verifying").to_string(),
                theme::text_muted(theme),
            ),
            ToolState::Failed(_) => (
                IconName::CircleAlert,
                t!("settings.tool_failed").to_string(),
                theme::error(theme),
            ),
        };

        let version = info
            .version
            .as_ref()
            .map(|version| t!("settings.tool_version", version = version.as_str()).to_string());

        let action = if !kind.is_managed() {
            None
        } else if busy {
            Some((
                format!("cancel-tool-{}", kind.id()),
                t!("action.cancel").to_string(),
                Command::CancelTool(kind),
            ))
        } else {
            let label_key = match info.state {
                ToolState::Missing => "action.install_tool",
                ToolState::Failed(_) => "action.retry",
                _ => "action.update_tool",
            };
            Some((
                format!("update-tool-{}", kind.id()),
                t!(label_key).to_string(),
                Command::UpdateTool(kind),
            ))
        };
        let action = action.map(|(id, label, command)| {
            Button::new(SharedString::from(id))
                .outline()
                .label(label)
                .on_click(cx.listener(move |this, _, _, _| {
                    let _ = this.commands.send(command.clone());
                }))
        });

        let progress = match &info.state {
            ToolState::Downloading {
                done_bytes,
                total_bytes,
            } => {
                let percent = total_bytes
                    .filter(|total| *total > 0)
                    .map(|total| (*done_bytes as f32 / total as f32 * 100.0).clamp(0.0, 100.0));
                let text = match total_bytes {
                    Some(total) if *total > 0 => t!(
                        "settings.tool_progress",
                        done = format_bytes(*done_bytes),
                        total = format_bytes(*total)
                    ),
                    _ => t!("settings.tool_downloaded", done = format_bytes(*done_bytes)),
                }
                .to_string();
                Some(
                    v_flex()
                        .w_full()
                        .gap(theme::SPACE_XS)
                        .child(
                            Progress::new(SharedString::from(format!(
                                "tool-progress-{}",
                                kind.id()
                            )))
                            .value(percent.unwrap_or(0.0))
                            .loading(percent.is_none())
                            .h(theme::PROGRESS_HEIGHT)
                            .w_full()
                            .accessibility_label(text.clone()),
                        )
                        .child(
                            theme::caption(div().text_color(theme::text_muted(theme))).child(text),
                        ),
                )
            }
            _ => None,
        };
        let failure = match &info.state {
            ToolState::Failed(error) => Some(t!(error.code.message_key()).to_string()),
            _ => None,
        };

        v_flex()
            .w_full()
            .gap(theme::SPACE_XS)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .w_full()
                    .gap(theme::SPACE_SM)
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                theme::body(
                                    div()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme::text(theme)),
                                )
                                .child(name),
                            )
                            .when_some(version, |this, version| {
                                this.child(
                                    theme::caption(div().text_color(theme::text_muted(theme)))
                                        .child(version),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(theme::SPACE_SM)
                            .child(
                                h_flex()
                                    .flex_row_dir(cx)
                                    .items_center()
                                    .gap(theme::SPACE_XS)
                                    .child(Icon::new(icon).with_size(px(16.)).text_color(color))
                                    .child(
                                        theme::caption(div().text_color(color).whitespace_nowrap())
                                            .child(label),
                                    ),
                            )
                            .when_some(action, |this, action| this.child(action)),
                    ),
            )
            .when_some(progress, |this, progress| this.child(progress))
            .when_some(failure, |this, message| {
                this.child(
                    theme::caption(div().whitespace_normal().text_color(theme::error(theme)))
                        .child(message),
                )
            })
    }

    fn render_top_bar(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let url_label = t!("url.placeholder").to_string();
        let add_label = t!("action.add").to_string();
        let settings_label = t!("action.settings").to_string();

        let header = h_flex()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .gap(theme::SPACE_MD)
            .px(theme::SPACE_LG)
            .py(theme::SPACE_MD)
            .child(
                v_flex()
                    .flex_shrink_0()
                    .child(
                        theme::title(div().text_color(theme::text(theme)))
                            .child(t!("app.name").to_string()),
                    )
                    .child(
                        theme::caption(div().text_color(theme::text_muted(theme)))
                            .child(t!("app.tagline").to_string()),
                    ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.url_input)
                        .aria_label(url_label)
                        .cleanable(true),
                ),
            )
            .child(
                Button::new("add-url")
                    .primary()
                    .label(add_label)
                    .on_click(cx.listener(|this, _, window, cx| this.submit_url(window, cx))),
            )
            .child(
                Button::new("toggle-settings")
                    .ghost()
                    .selected(self.settings_open)
                    .icon(IconName::Settings)
                    .tooltip(settings_label.clone())
                    .accessibility_label(settings_label)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_open = !this.settings_open;
                        cx.notify();
                    })),
            );

        v_flex()
            .w_full()
            .flex_shrink_0()
            .bg(theme::background(theme))
            .border_b_1()
            .border_color(theme::border(theme))
            .child(header)
            .when_some(self.url_error, |this, code| {
                this.child(
                    h_flex()
                        .flex_row_dir(cx)
                        .items_start()
                        .gap(theme::SPACE_XS)
                        .w_full()
                        .px(theme::SPACE_LG)
                        .pb(theme::SPACE_SM)
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .with_size(px(16.))
                                .text_color(theme::error(theme))
                                .flex_shrink_0(),
                        )
                        .child(
                            theme::body(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(theme::error(theme)),
                            )
                            .child(t!(code.message_key()).to_string()),
                        ),
                )
            })
            .when(!matches!(self.preview, PreviewState::Idle), |this| {
                this.child(self.render_preview_panel(theme, cx))
            })
    }

    fn render_preview_thumbnail(
        thumbnail: Option<&PathBuf>,
        theme: &gpui_component::theme::Theme,
    ) -> impl IntoElement + use<> {
        let placeholder_icon = Icon::new(IconName::Image)
            .with_size(px(24.))
            .text_color(theme::text_muted(theme));
        let fallback_color = theme::text_muted(theme);
        div()
            .w(px(160.))
            .h(px(90.))
            .flex_shrink_0()
            .overflow_hidden()
            .rounded(theme::RADIUS_MD)
            .bg(theme::fill(theme))
            .flex()
            .items_center()
            .justify_center()
            .when_some(thumbnail, |this, path| {
                this.child(
                    img(ImageSource::from(path.to_path_buf()))
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .with_fallback(move || {
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::Image)
                                        .with_size(px(24.))
                                        .text_color(fallback_color),
                                )
                                .into_any_element()
                        }),
                )
            })
            .when(thumbnail.is_none(), |this| this.child(placeholder_icon))
    }

    fn render_option_checkboxes(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let audio_label = t!("preview.audio_only").to_string();
        let subtitles_label = t!("preview.subtitles").to_string();
        let playlist_label = t!("preview.playlist").to_string();
        h_flex()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_center()
            .w_full()
            .gap(theme::SPACE_MD)
            .child(
                Checkbox::new("option-audio-only")
                    .checked(self.add_options.audio_only)
                    .label(audio_label)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_audio_only(*checked, cx);
                    })),
            )
            .child(
                Checkbox::new("option-subtitles")
                    .checked(self.add_options.subtitles)
                    .label(subtitles_label)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_subtitles(*checked, cx);
                    })),
            )
            .child(
                Checkbox::new("option-playlist")
                    .checked(self.add_options.playlist)
                    .label(playlist_label)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_playlist(*checked, cx);
                    })),
            )
    }

    fn render_quality_choices(
        &self,
        info: &MediaInfo,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let quality_label = t!("preview.quality").to_string();
        h_flex()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_center()
            .w_full()
            .gap(theme::SPACE_SM)
            .child(
                theme::caption(
                    div()
                        .text_color(theme::text_muted(theme))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(quality_label.clone()),
            )
            .children(quality_choices(info).into_iter().map(|choice| {
                let selected = self.add_options.quality == choice.height();
                let height = choice.height();
                let id = match height {
                    Some(height) => format!("quality-{height}"),
                    None => "quality-best".to_string(),
                };
                let label = choice.label();
                Button::new(SharedString::from(id))
                    .outline()
                    .selected(selected)
                    .disabled(self.add_options.audio_only)
                    .label(label.clone())
                    .accessibility_label(format!("{quality_label}: {label}"))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_quality(height, cx)))
            }))
    }

    fn render_preview_ready(
        &self,
        url: &str,
        info: &MediaInfo,
        thumbnail: Option<&PathBuf>,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let explicit_title = info
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty());
        let title_is_url = explicit_title.is_none();
        let title_text = match explicit_title {
            Some(title) => title.to_string(),
            None => display_url_title(url),
        };
        let mut title_div = div()
            .min_w_0()
            .whitespace_normal()
            .text_color(theme::text(theme));
        if title_is_url {
            title_div = title_div.font_family(theme.mono_font_family.clone());
        }
        let title_el = theme::heading(title_div).child(if title_is_url {
            ltr_isolate(&title_text)
        } else {
            title_text
        });

        let mut metadata_parts: Vec<AnyElement> = Vec::new();
        if let Some(uploader) = info
            .uploader
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            metadata_parts.push(
                theme::caption(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(theme::text_muted(theme)),
                )
                .child(t!("preview.uploader", name = uploader).to_string())
                .into_any_element(),
            );
        }
        if let Some(seconds) = info.duration_secs {
            if !metadata_parts.is_empty() {
                metadata_parts.push(
                    theme::caption(div().text_color(theme::text_muted(theme)))
                        .child("·")
                        .into_any_element(),
                );
            }
            let duration = ltr_isolate(&format_eta(seconds));
            metadata_parts.push(
                theme::caption(div().text_color(theme::text_muted(theme)))
                    .child(t!("preview.duration", duration = duration).to_string())
                    .into_any_element(),
            );
        }
        let metadata = if metadata_parts.is_empty() {
            None
        } else {
            Some(
                h_flex()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .gap(theme::SPACE_XS)
                    .children(metadata_parts),
            )
        };
        let url_line = theme::caption(
            div()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme::text_muted(theme)),
        )
        .child(ltr_isolate(url));
        let close_label = t!("preview.dismiss").to_string();

        let header = h_flex()
            .flex_row_dir(cx)
            .items_start()
            .justify_between()
            .gap(theme::SPACE_SM)
            .w_full()
            .child(div().flex_1().min_w_0().child(title_el))
            .child(Self::icon_action(
                "dismiss-preview".to_string(),
                IconName::X,
                close_label,
                cx,
                |this, cx| this.dismiss_preview(cx),
            ));

        let details = v_flex()
            .flex_1()
            .min_w_0()
            .gap(theme::SPACE_XS)
            .child(header)
            .when_some(metadata, |this, row| this.child(row))
            .child(url_line);

        let has_quality_choices = quality_choices(info).len() > 1;
        let download_label = t!("preview.download").to_string();
        v_flex()
            .w_full()
            .gap(theme::SPACE_SM)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_start()
                    .gap(theme::SPACE_MD)
                    .w_full()
                    .child(Self::render_preview_thumbnail(thumbnail, theme))
                    .child(details),
            )
            .when(has_quality_choices, |this| {
                this.child(self.render_quality_choices(info, theme, cx))
            })
            .child(self.render_option_checkboxes(cx))
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(theme::SPACE_SM)
                    .child(
                        Button::new("download-preview")
                            .primary()
                            .icon(IconName::ArrowDownToLine)
                            .label(download_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_previewed_url(window, cx);
                            })),
                    ),
            )
    }

    fn render_preview_failed(
        &self,
        url: &str,
        error: ErrorCode,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let message = t!(error.message_key()).to_string();
        let add_anyway_label = t!("preview.add_anyway").to_string();
        let retry_label = t!("action.retry").to_string();
        let close_label = t!("preview.dismiss").to_string();
        v_flex()
            .w_full()
            .gap(theme::SPACE_SM)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_start()
                    .gap(theme::SPACE_SM)
                    .w_full()
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .with_size(px(16.))
                            .text_color(theme::error(theme))
                            .flex_shrink_0(),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(theme::SPACE_XS)
                            .child(
                                theme::body(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(theme::error(theme)),
                                )
                                .child(message),
                            )
                            .child(
                                theme::caption(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme::text_muted(theme)),
                                )
                                .child(ltr_isolate(url)),
                            ),
                    )
                    .child(Self::icon_action(
                        "dismiss-preview".to_string(),
                        IconName::X,
                        close_label,
                        cx,
                        |this, cx| this.dismiss_preview(cx),
                    )),
            )
            .child(self.render_option_checkboxes(cx))
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .gap(theme::SPACE_SM)
                    .child(
                        Button::new("retry-preview")
                            .primary()
                            .icon(IconName::RotateCcw)
                            .label(retry_label)
                            .on_click(cx.listener(|this, _, _, cx| this.retry_preview(cx))),
                    )
                    .child(
                        Button::new("add-anyway")
                            .outline()
                            .label(add_anyway_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_previewed_url(window, cx);
                            })),
                    ),
            )
    }

    fn render_preview_panel(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel = v_flex()
            .w_full()
            .px(theme::SPACE_LG)
            .pt(theme::SPACE_SM)
            .pb(theme::SPACE_MD)
            .gap(theme::SPACE_SM)
            .border_t_1()
            .border_color(theme::border(theme));
        match &self.preview {
            PreviewState::Idle => panel.into_any_element(),
            PreviewState::Loading { url, .. } => {
                let loading_label = t!("preview.loading").to_string();
                let close_label = t!("preview.dismiss").to_string();
                panel
                    .child(
                        h_flex()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(theme::SPACE_SM)
                            .w_full()
                            .child(Spinner::new().with_size(px(16.)).color(theme.primary))
                            .child(
                                theme::body(div().text_color(theme::text(theme)))
                                    .child(loading_label),
                            )
                            .child(
                                theme::caption(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme::text_muted(theme)),
                                )
                                .child(ltr_isolate(url)),
                            )
                            .child(Self::icon_action(
                                "dismiss-preview".to_string(),
                                IconName::X,
                                close_label,
                                cx,
                                |this, cx| this.dismiss_preview(cx),
                            )),
                    )
                    .into_any_element()
            }
            PreviewState::Ready {
                url,
                info,
                thumbnail,
                ..
            } => self
                .render_preview_ready(url, info, thumbnail.as_ref(), theme, cx)
                .into_any_element(),
            PreviewState::Failed { url, error, .. } => self
                .render_preview_failed(url, *error, theme, cx)
                .into_any_element(),
        }
    }

    fn filter_button(
        &self,
        filter: Filter,
        count: usize,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> Button {
        let label = t!(format!("filter.{}", filter.key())).to_string();
        let selected = self.filter == filter && !self.settings_open;
        let icon_color = if selected {
            theme.primary
        } else {
            theme::text_muted(theme)
        };
        Button::new(SharedString::from(format!("filter-{}", filter.key())))
            .ghost()
            .selected(selected)
            .w_full()
            .accessibility_label(format!("{label}, {count}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.filter = filter;
                this.settings_open = false;
                cx.notify();
            }))
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .gap(theme::SPACE_SM)
                    .child(
                        Icon::new(filter.icon())
                            .with_size(px(16.))
                            .text_color(icon_color),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(
                        theme::caption(div().text_color(theme::text_muted(theme)))
                            .child(count.to_string()),
                    ),
            )
    }

    fn render_sidebar(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        v_flex()
            .w(px(220.))
            .h_full()
            .flex_shrink_0()
            .bg(theme::surface(theme))
            .border_e(px(1.), cx)
            .border_color(theme::border(theme))
            .p(theme::SPACE_MD)
            .gap(theme::SPACE_XS)
            .child(
                theme::caption(
                    div()
                        .px(theme::SPACE_SM)
                        .pb(theme::SPACE_XS)
                        .text_color(theme::text_muted(theme))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(t!("sidebar.title").to_string()),
            )
            .children(Filter::ALL.into_iter().map(|filter| {
                let count = self
                    .tasks
                    .iter()
                    .filter(|task| filter.matches(task.status))
                    .count();
                self.filter_button(filter, count, theme, cx)
            }))
    }

    fn render_empty_state(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let key = self.filter.key();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(theme::SPACE_MD)
            .p(theme::SPACE_2XL)
            .child(
                div()
                    .size(px(48.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_MD)
                    .bg(theme::surface(theme))
                    .child(
                        Icon::new(self.filter.icon())
                            .with_size(px(20.))
                            .text_color(theme::text_muted(theme)),
                    ),
            )
            .child(
                theme::heading(
                    div()
                        .text_color(theme::text(theme))
                        .whitespace_normal()
                        .text_center(),
                )
                .child(t!(format!("empty.{key}.title")).to_string()),
            )
            .child(
                theme::body(
                    div()
                        .text_color(theme::text_muted(theme))
                        .whitespace_normal()
                        .text_center(),
                )
                .child(t!(format!("empty.{key}.body")).to_string()),
            )
            .when(self.filter == Filter::All, |this| {
                this.child(
                    Button::new("empty-paste-link")
                        .outline()
                        .icon(IconName::ClipboardPaste)
                        .label(t!("action.paste_link").to_string())
                        .on_click(cx.listener(|this, _, window, cx| this.paste_link(window, cx))),
                )
            })
    }

    fn task_controls(
        &self,
        task: &DownloadTask,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = task.id;
        let status = task.status;
        let pause_label = t!("action.pause").to_string();
        let resume_label = t!("action.resume").to_string();
        let cancel_label = t!("action.cancel").to_string();
        let retry_label = t!("action.retry").to_string();
        let remove_label = t!("action.remove").to_string();
        let open_label = t!("action.open_file").to_string();
        let folder_label = t!("action.open_folder").to_string();
        let completed_path = if status == Status::Completed {
            task.output_path.clone()
        } else {
            None
        };

        h_flex()
            .flex_row_dir(cx)
            .items_center()
            .flex_shrink_0()
            .gap(theme::SPACE_XS)
            .when(status == Status::Queued || status.is_active(), |this| {
                this.child(Self::icon_action(
                    format!("pause-{id}"),
                    IconName::Pause,
                    pause_label.clone(),
                    cx,
                    move |this, cx| this.send_command(Command::Pause(id), cx),
                ))
            })
            .when(status == Status::Paused, |this| {
                this.child(Self::icon_action(
                    format!("resume-{id}"),
                    IconName::Play,
                    resume_label.clone(),
                    cx,
                    move |this, cx| this.send_command(Command::Resume(id), cx),
                ))
            })
            .when(
                matches!(
                    status,
                    Status::Queued
                        | Status::Fetching
                        | Status::Downloading
                        | Status::Processing
                        | Status::Paused
                ),
                |this| {
                    let confirming = self.pending_cancel == Some(id);
                    this.child(
                        Self::icon_action(
                            format!("cancel-{id}"),
                            IconName::X,
                            cancel_label.clone(),
                            cx,
                            move |this, cx| this.on_cancel_click(id, cx),
                        )
                        .danger()
                        .outline()
                        .disabled(confirming),
                    )
                },
            )
            .when_some(completed_path, |this, path| {
                let play_path = path.clone();
                let folder_path = path;
                this.child(Self::icon_action(
                    format!("open-file-{id}"),
                    IconName::Play,
                    open_label.clone(),
                    cx,
                    move |_this, cx| cx.open_with_system(&play_path),
                ))
                .child(Self::icon_action(
                    format!("open-folder-{id}"),
                    IconName::FolderOpen,
                    folder_label.clone(),
                    cx,
                    move |_this, cx| cx.reveal_path(&folder_path),
                ))
            })
            .when(status == Status::Failed, |this| {
                this.child(Self::icon_action(
                    format!("retry-{id}"),
                    IconName::RotateCcw,
                    retry_label.clone(),
                    cx,
                    move |this, cx| this.send_command(Command::Retry(id), cx),
                ))
            })
            .when(status.is_removable(), |this| {
                this.child(Self::icon_action(
                    format!("remove-{id}"),
                    IconName::Trash,
                    remove_label.clone(),
                    cx,
                    move |this, cx| this.send_command(Command::Remove(id), cx),
                ))
            })
    }

    fn render_task_card(
        &self,
        task: &DownloadTask,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = task.id;
        let status = task.status;
        let color = theme::status_color(status, theme);
        let status_label = t!(format!("status.{}", status.as_db_str())).to_string();

        let explicit_title = task
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty());
        let title_is_url = explicit_title.is_none();
        let title_text = match explicit_title {
            Some(title) => title.to_string(),
            None => display_url_title(&task.url),
        };
        let progress_label = format!("{title_text}, {status_label}");

        let mut title_div = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(theme::text(theme));
        if title_is_url {
            title_div = title_div.font_family(theme.mono_font_family.clone());
        }
        let title_el = theme::heading(title_div).child(if title_is_url {
            ltr_isolate(&title_text)
        } else {
            title_text.clone()
        });

        let thumbnail = div()
            .size(px(56.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_MD)
            .bg(theme::fill(theme))
            .child(
                Icon::new(engine_icon(task.engine))
                    .with_size(px(20.))
                    .text_color(theme::text_muted(theme)),
            );

        let status_row = h_flex()
            .flex_row_dir(cx)
            .items_center()
            .gap(theme::SPACE_XS)
            .child(
                Icon::new(theme::status_icon(status))
                    .with_size(px(16.))
                    .text_color(color),
            )
            .child(theme::caption(div().text_color(color).whitespace_nowrap()).child(status_label));

        let has_url_line = !title_is_url;
        let url_line = theme::caption(
            div()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme::text_muted(theme)),
        )
        .child(ltr_isolate(&task.url));

        let fraction = task.progress.fraction();
        let progress_value = match fraction {
            Some(value) => value * 100.0,
            None if status == Status::Completed => 100.0,
            None => 0.0,
        };
        let loading = status.is_active() && fraction.is_none();
        let progress = Progress::new(SharedString::from(format!("task-progress-{id}")))
            .value(progress_value)
            .color(color)
            .loading(loading)
            .h(theme::PROGRESS_HEIGHT)
            .w_full()
            .accessibility_label(progress_label);

        let details = task_details(task);
        let error_message = if status == Status::Failed {
            Some(match &task.error {
                Some(error) => t!(error.code.message_key()).to_string(),
                None => t!("error.unknown").to_string(),
            })
        } else {
            None
        };
        let saved_path = task
            .output_path
            .as_deref()
            .map(|path| path.display().to_string());
        let confirming = self.pending_cancel == Some(id);
        let confirm_label = t!("card.cancel_confirm").to_string();
        let confirm_cancel_label = t!("action.confirm_cancel").to_string();
        let keep_label = t!("action.keep_download").to_string();
        let controls = self.task_controls(task, cx);

        let content = v_flex()
            .flex_1()
            .min_w_0()
            .gap(theme::SPACE_SM)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_start()
                    .justify_between()
                    .gap(theme::SPACE_SM)
                    .w_full()
                    .child(title_el)
                    .child(controls),
            )
            .child(status_row)
            .when(has_url_line, |this| this.child(url_line))
            .child(progress)
            .when_some(details, |this, details| {
                this.child(
                    theme::caption(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(theme::text_muted(theme)),
                    )
                    .child(details),
                )
            })
            .when_some(error_message, |this, message| {
                this.child(
                    h_flex()
                        .flex_row_dir(cx)
                        .items_start()
                        .gap(theme::SPACE_XS)
                        .w_full()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .with_size(px(16.))
                                .text_color(theme::error(theme))
                                .flex_shrink_0(),
                        )
                        .child(
                            theme::body(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(theme::error(theme)),
                            )
                            .child(message),
                        ),
                )
            })
            .when_some(saved_path, |this, path| {
                this.child(
                    h_flex()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(theme::SPACE_XS)
                        .w_full()
                        .min_w_0()
                        .child(
                            theme::caption(
                                div().flex_shrink_0().text_color(theme::text_muted(theme)),
                            )
                            .child(t!("card.saved_to_label").to_string()),
                        )
                        .child(
                            theme::caption(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme::text_muted(theme)),
                            )
                            .child(ltr_isolate(&path)),
                        ),
                )
            })
            .when(confirming, |this| {
                this.child(
                    h_flex()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(theme::SPACE_SM)
                        .w_full()
                        .p(theme::SPACE_SM)
                        .rounded(theme::RADIUS_SM)
                        .bg(theme::background(theme))
                        .child(
                            theme::body(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(theme::text(theme)),
                            )
                            .child(confirm_label),
                        )
                        .child(
                            Button::new(SharedString::from(format!("confirm-cancel-{id}")))
                                .danger()
                                .label(confirm_cancel_label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.on_confirm_cancel(id, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("keep-download-{id}")))
                                .outline()
                                .label(keep_label)
                                .on_click(cx.listener(|this, _, _, cx| this.keep_download(cx))),
                        ),
                )
            });

        v_flex()
            .w_full()
            .p(theme::SPACE_LG)
            .bg(theme::surface(theme))
            .border_1()
            .border_color(theme::border(theme))
            .rounded(theme::RADIUS_MD)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_start()
                    .gap(theme::SPACE_MD)
                    .w_full()
                    .child(thumbnail)
                    .child(content),
            )
    }

    fn render_task_area(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let visible: Vec<&DownloadTask> = self
            .tasks
            .iter()
            .filter(|task| self.filter.matches(task.status))
            .collect();

        let body = if visible.is_empty() {
            self.render_empty_state(theme, cx).into_any_element()
        } else {
            v_flex()
                .w_full()
                .p(theme::SPACE_XL)
                .gap(theme::SPACE_MD)
                .children(
                    visible
                        .into_iter()
                        .map(|task| self.render_task_card(task, theme, cx)),
                )
                .into_any_element()
        };

        v_flex().size_full().overflow_y_scrollbar().child(body)
    }

    fn render_settings(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let header = h_flex()
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .w_full()
            .gap(theme::SPACE_MD)
            .child(
                theme::title(div().text_color(theme::text(theme)))
                    .child(t!("settings.title").to_string()),
            )
            .child(Self::icon_action(
                "close-settings".to_string(),
                IconName::X,
                t!("action.close_settings").to_string(),
                cx,
                |this, cx| {
                    this.settings_open = false;
                    cx.notify();
                },
            ));

        let languages = h_flex()
            .flex_row_dir(cx)
            .flex_wrap()
            .gap(theme::SPACE_SM)
            .children(SUPPORTED_LANGUAGES.into_iter().map(|code| {
                let label = t!(format!("languages.{code}")).to_string();
                let selected = self.settings.language == code;
                Button::new(SharedString::from(format!("language-{code}")))
                    .outline()
                    .selected(selected)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.select_language(code, cx)))
            }));

        let themes = h_flex()
            .flex_row_dir(cx)
            .flex_wrap()
            .gap(theme::SPACE_SM)
            .children(SUPPORTED_THEMES.into_iter().map(|code| {
                let (label, icon) = match code {
                    "light" => (t!("settings.theme_light").to_string(), IconName::Sun),
                    "dark" => (t!("settings.theme_dark").to_string(), IconName::Moon),
                    _ => (t!("settings.theme_system").to_string(), IconName::Monitor),
                };
                let selected = self.settings.theme == code;
                Button::new(SharedString::from(format!("theme-{code}")))
                    .outline()
                    .selected(selected)
                    .icon(icon)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.select_theme(code, cx)))
            }));

        let folder_block = v_flex()
            .w_full()
            .gap(theme::SPACE_XS)
            .child(
                h_flex()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(theme::SPACE_SM)
                    .w_full()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.folder_input)
                                .aria_label(t!("settings.download_dir").to_string())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        Button::new("browse-folder")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label(t!("action.browse_folder").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.browse_folder(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("apply-folder")
                            .outline()
                            .label(t!("action.apply_folder").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.apply_folder(cx))),
                    ),
            )
            .child(
                theme::caption(div().text_color(theme::text_muted(theme)))
                    .child(t!("settings.download_dir_hint").to_string()),
            );

        let count = self.settings.max_concurrent;
        let concurrent_controls = h_flex()
            .flex_row_dir(cx)
            .items_center()
            .gap(theme::SPACE_SM)
            .child(
                Button::new("concurrent-decrease")
                    .outline()
                    .icon(IconName::Minus)
                    .tooltip(t!("action.decrease").to_string())
                    .accessibility_label(t!("action.decrease").to_string())
                    .disabled(count <= 1)
                    .on_click(cx.listener(|this, _, _, cx| this.adjust_concurrent(-1, cx))),
            )
            .child(
                theme::heading(
                    div()
                        .w(px(40.))
                        .text_center()
                        .text_color(theme::text(theme)),
                )
                .child(count.to_string()),
            )
            .child(
                Button::new("concurrent-increase")
                    .outline()
                    .icon(IconName::Plus)
                    .tooltip(t!("action.increase").to_string())
                    .accessibility_label(t!("action.increase").to_string())
                    .disabled(count >= MAX_CONCURRENT_LIMIT)
                    .on_click(cx.listener(|this, _, _, cx| this.adjust_concurrent(1, cx))),
            );

        let speed_controls = v_flex()
            .w_full()
            .gap(theme::SPACE_XS)
            .child(
                div().w(px(180.)).child(
                    Input::new(&self.speed_input)
                        .aria_label(t!("settings.speed_limit").to_string())
                        .cleanable(true),
                ),
            )
            .when(self.speed_error, |this| {
                this.child(
                    h_flex()
                        .flex_row_dir(cx)
                        .items_start()
                        .gap(theme::SPACE_XS)
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .with_size(px(16.))
                                .text_color(theme::error(theme))
                                .flex_shrink_0(),
                        )
                        .child(
                            theme::caption(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(theme::error(theme)),
                            )
                            .child(t!("settings.speed_invalid").to_string()),
                        ),
                )
            })
            .when(
                !self.speed_error && self.settings.speed_limit_kbps == 0,
                |this| {
                    this.child(
                        theme::caption(div().text_color(theme::text_muted(theme)))
                            .child(t!("settings.speed_unlimited").to_string()),
                    )
                },
            );

        let tools_box = v_flex()
            .w_full()
            .gap(theme::SPACE_MD)
            .p(theme::SPACE_MD)
            .rounded(theme::RADIUS_MD)
            .bg(theme::surface(theme))
            .border_1()
            .border_color(theme::border(theme))
            .children(
                ToolKind::ALL
                    .into_iter()
                    .map(|kind| self.tool_row(self.tools.get(kind), theme, cx)),
            )
            .child(
                theme::caption(
                    div()
                        .whitespace_normal()
                        .text_color(theme::text_muted(theme)),
                )
                .child(t!("settings.tools_hint").to_string()),
            );

        let content = v_flex()
            .w_full()
            .p(theme::SPACE_XL)
            .gap(theme::SPACE_XL)
            .child(header)
            .child(settings_section(
                t!("settings.language").to_string(),
                theme,
                languages,
            ))
            .child(settings_section(
                t!("settings.theme").to_string(),
                theme,
                themes,
            ))
            .child(settings_section(
                t!("settings.download_dir").to_string(),
                theme,
                folder_block,
            ))
            .child(settings_section(
                t!("settings.concurrent").to_string(),
                theme,
                concurrent_controls,
            ))
            .child(settings_section(
                t!("settings.speed_limit").to_string(),
                theme,
                speed_controls,
            ))
            .child(settings_section(
                t!("settings.tools").to_string(),
                theme,
                tools_box,
            ));

        v_flex().size_full().overflow_y_scrollbar().child(content)
    }

    fn render_body(
        &self,
        theme: &gpui_component::theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let main: AnyElement = if self.settings_open {
            self.render_settings(theme, cx).into_any_element()
        } else {
            self.render_task_area(theme, cx).into_any_element()
        };

        h_flex()
            .flex_row_dir(cx)
            .items_stretch()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(self.render_sidebar(theme, cx))
            .child(div().flex_1().min_w_0().min_h_0().h_full().child(main))
    }
}

impl Render for MainWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let top_bar = self.render_top_bar(&theme, cx);
        let body = self.render_body(&theme, cx);

        v_flex()
            .size_full()
            .bg(theme::background(&theme))
            .text_color(theme::text(&theme))
            .font_family(theme.font_family.clone())
            .child(top_bar)
            .child(body)
    }
}

fn settings_section<E: IntoElement>(
    label: String,
    theme: &gpui_component::theme::Theme,
    content: E,
) -> impl IntoElement {
    v_flex()
        .w_full()
        .gap(theme::SPACE_SM)
        .child(
            theme::caption(
                div()
                    .text_color(theme::text_muted(theme))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(label),
        )
        .child(content)
}

fn speed_text(kbps: u32) -> String {
    if kbps == 0 {
        String::new()
    } else {
        kbps.to_string()
    }
}

fn engine_icon(engine: jalb::core::EngineKind) -> IconName {
    match engine {
        jalb::core::EngineKind::Ytdlp => IconName::Film,
        jalb::core::EngineKind::Http => IconName::FileDown,
        jalb::core::EngineKind::Gallery => IconName::Images,
    }
}

/// Quality choices offered for a preview: best plus each distinct height found
/// in the probed formats, highest first.
fn quality_choices(info: &MediaInfo) -> Vec<QualityChoice> {
    let mut heights: Vec<u32> = info
        .formats
        .iter()
        .filter_map(|format| format.height)
        .filter(|height| *height > 0)
        .collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let mut choices = Vec::with_capacity(heights.len() + 1);
    choices.push(QualityChoice::Best);
    choices.extend(heights.into_iter().map(QualityChoice::Height));
    choices
}

/// Translation key for an engine stage string.
fn stage_key(stage: &str) -> &'static str {
    match stage {
        "download" => "stage.download",
        "merge" => "stage.merge",
        "audio" => "stage.audio",
        "completed" => "stage.completed",
        _ => "stage.processing",
    }
}

/// Title shown when a task has no metadata title: the URL without its scheme.
fn display_url_title(url: &str) -> String {
    let without_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let trimmed = without_scheme.trim_end_matches('/');
    if trimmed.is_empty() {
        url.to_string()
    } else {
        trimmed.to_string()
    }
}

fn ltr_isolate(value: &str) -> String {
    format!("\u{2066}{value}\u{2069}")
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn format_eta(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// Formats the progress details line for a card, or returns `None` when there
/// is nothing to show yet.
fn task_details(task: &DownloadTask) -> Option<String> {
    let status = task.status;
    let progress = &task.progress;
    let mut parts: Vec<String> = Vec::new();

    if status.is_active() || status == Status::Paused {
        if let Some(stage) = progress.stage.as_deref() {
            parts.push(t!(stage_key(stage)).to_string());
        }
        if let Some(total) = progress.items_total {
            let done = progress.items_done.unwrap_or(0).to_string();
            let total = total.to_string();
            parts.push(t!("card.items", done = done, total = total).to_string());
        } else if let Some(total) = progress.total_bytes {
            let done = format_bytes(progress.done_bytes);
            let total = format_bytes(total);
            parts.push(t!("card.progress", done = done, total = total).to_string());
        } else if let Some(done) = progress.items_done {
            let done = done.to_string();
            parts.push(t!("card.items_done", done = done).to_string());
        } else if progress.done_bytes > 0 {
            let done = format_bytes(progress.done_bytes);
            parts.push(t!("card.downloaded", done = done).to_string());
        }
        if status.is_active() {
            if let Some(speed) = progress
                .speed_bps
                .filter(|speed| speed.is_finite() && *speed > 0.0)
            {
                let speed = format_bytes(speed.round() as u64);
                parts.push(t!("card.speed", speed = speed).to_string());
            }
            if let Some(eta) = progress.eta_secs {
                let eta = format_eta(eta);
                parts.push(t!("card.eta", eta = eta).to_string());
            }
        }
    } else if status == Status::Completed
        && let Some(total) = progress.items_total
    {
        let done = progress.items_done.unwrap_or(total).to_string();
        let total = total.to_string();
        parts.push(t!("card.items", done = done, total = total).to_string());
    }

    if parts.is_empty() {
        None
    } else {
        Some(
            parts
                .iter()
                .map(|part| ltr_isolate(part))
                .collect::<Vec<_>>()
                .join(" \u{00B7} "),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_choices_are_sorted_and_deduplicated() {
        let info = MediaInfo {
            formats: vec![
                jalb::core::FormatInfo {
                    id: "a".into(),
                    label: "a".into(),
                    height: Some(720),
                    ext: None,
                },
                jalb::core::FormatInfo {
                    id: "b".into(),
                    label: "b".into(),
                    height: Some(1080),
                    ext: None,
                },
                jalb::core::FormatInfo {
                    id: "c".into(),
                    label: "c".into(),
                    height: Some(720),
                    ext: None,
                },
                jalb::core::FormatInfo {
                    id: "d".into(),
                    label: "d".into(),
                    height: None,
                    ext: None,
                },
                jalb::core::FormatInfo {
                    id: "e".into(),
                    label: "e".into(),
                    height: Some(0),
                    ext: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            quality_choices(&info),
            vec![
                QualityChoice::Best,
                QualityChoice::Height(1080),
                QualityChoice::Height(720),
            ]
        );
        assert_eq!(
            quality_choices(&MediaInfo::default()),
            vec![QualityChoice::Best]
        );
    }

    #[test]
    fn add_options_convert_to_core_options() {
        let options = AddOptions {
            quality: Some(720),
            audio_only: false,
            subtitles: true,
            playlist: true,
        };
        let core = options.to_core();
        assert_eq!(core.quality.as_deref(), Some("720p"));
        assert!(!core.audio_only);
        assert!(core.subtitles);
        assert!(core.playlist);
        assert!(core.output_dir.is_none());
        assert!(core.engine.is_none());

        let audio = AddOptions {
            quality: Some(1080),
            audio_only: true,
            ..AddOptions::default()
        };
        let core = audio.to_core();
        assert!(core.audio_only);
        assert!(core.quality.is_none());
        assert_eq!(AddOptions::default().to_core(), Options::default());
    }

    #[test]
    fn preview_state_ignores_stale_responses() {
        let mut state = PreviewState::Idle;
        assert_eq!(state.url(), None);
        state.begin(1, "https://example.com/one".into());
        assert!(state.is_loading_for("https://example.com/one"));
        assert_eq!(state.loading_id(), Some(1));

        // A response for another request id is ignored.
        assert!(!state.apply_ready(2, MediaInfo::default(), None));
        assert!(!state.apply_failed(2, ErrorCode::Network));
        assert!(matches!(state, PreviewState::Loading { .. }));

        let info = MediaInfo {
            title: Some("One".into()),
            ..Default::default()
        };
        assert!(state.apply_ready(1, info.clone(), None));
        assert!(state.is_addable_for("https://example.com/one"));
        assert!(!state.is_addable_for("https://example.com/two"));
        assert_eq!(state.loading_id(), None);
        match &state {
            PreviewState::Ready {
                request_id,
                url,
                info: got,
                thumbnail,
            } => {
                assert_eq!(*request_id, 1);
                assert_eq!(url, "https://example.com/one");
                assert_eq!(got, &info);
                assert!(thumbnail.is_none());
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // Dismissing a finished preview does not need a cancellation.
        assert_eq!(state.dismiss(), None);
        assert_eq!(state, PreviewState::Idle);

        state.begin(3, "https://example.com/three".into());
        assert!(state.apply_failed(3, ErrorCode::Network));
        assert!(state.is_addable_for("https://example.com/three"));
        assert_eq!(state.dismiss(), None);
        state.begin(4, "https://example.com/four".into());
        assert_eq!(state.dismiss(), Some(4));
        assert_eq!(state, PreviewState::Idle);
    }

    #[test]
    fn bytes_and_eta_formatting() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_eta(42), "0:42");
        assert_eq!(format_eta(605), "10:05");
        assert_eq!(format_eta(3661), "1:01:01");
    }

    #[test]
    fn url_isolation_and_fallback_title() {
        assert_eq!(
            ltr_isolate("https://example.com"),
            "\u{2066}https://example.com\u{2069}"
        );
        assert_eq!(
            display_url_title("https://example.com/video/"),
            "example.com/video"
        );
        assert_eq!(display_url_title("https://example.com/"), "example.com");
        assert_eq!(display_url_title("https://"), "https://");
    }

    #[test]
    fn filters_match_statuses() {
        assert!(Filter::All.matches(Status::Cancelled));
        assert!(Filter::Active.matches(Status::Queued));
        assert!(Filter::Active.matches(Status::Downloading));
        assert!(!Filter::Active.matches(Status::Cancelled));
        assert!(Filter::Completed.matches(Status::Completed));
        assert!(Filter::Failed.matches(Status::Failed));
    }

    #[test]
    fn stage_keys_fall_back_to_processing() {
        assert_eq!(stage_key("download"), "stage.download");
        assert_eq!(stage_key("merge"), "stage.merge");
        assert_eq!(stage_key("audio"), "stage.audio");
        assert_eq!(stage_key("completed"), "stage.completed");
        assert_eq!(stage_key("processing"), "stage.processing");
        assert_eq!(stage_key("something-new"), "stage.processing");
    }

    #[test]
    fn speed_text_hides_unlimited_value() {
        assert_eq!(speed_text(0), "");
        assert_eq!(speed_text(500), "500");
    }

    fn parse_flat_yaml(source: &str) -> Vec<(String, String)> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut entries = Vec::new();
        for line in source.lines() {
            let line = line.trim_end();
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.len() - trimmed.len();
            let (key, value) = trimmed
                .split_once(':')
                .unwrap_or_else(|| panic!("invalid locale line: {line}"));
            let key = key.trim();
            let value = value.trim();
            while stack.last().is_some_and(|(level, _)| *level >= indent) {
                stack.pop();
            }
            if value.is_empty() {
                stack.push((indent, key.to_string()));
            } else {
                let mut path: Vec<&str> = stack.iter().map(|(_, part)| part.as_str()).collect();
                path.push(key);
                entries.push((path.join("."), value.trim_matches('"').to_string()));
            }
        }
        entries
    }

    fn locale_catalogs() -> Vec<(&'static str, Vec<(String, String)>)> {
        SUPPORTED_LANGUAGES
            .into_iter()
            .map(|code| {
                let source = match code {
                    "en" => include_str!("../../locales/en.yml"),
                    "ar" => include_str!("../../locales/ar.yml"),
                    "fr" => include_str!("../../locales/fr.yml"),
                    other => panic!("no embedded locale for {other}"),
                };
                (code, parse_flat_yaml(source))
            })
            .collect()
    }

    fn placeholders(value: &str) -> Vec<&str> {
        let mut names = Vec::new();
        let mut rest = value;
        while let Some(start) = rest.find("%{") {
            rest = &rest[start + 2..];
            let Some(end) = rest.find('}') else {
                break;
            };
            names.push(&rest[..end]);
            rest = &rest[end + 1..];
        }
        names.sort_unstable();
        names
    }

    fn contains_arabic(value: &str) -> bool {
        value
            .chars()
            .any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch))
    }

    #[test]
    fn locale_catalogs_match_keys_and_placeholders() {
        let catalogs = locale_catalogs();
        let (_, english) = &catalogs[0];
        for (key, english_value) in english {
            assert!(
                !english_value.trim().is_empty(),
                "empty English value for {key}"
            );
            for (code, catalog) in &catalogs[1..] {
                let Some((_, value)) = catalog.iter().find(|(entry, _)| entry == key) else {
                    panic!("locale `{code}` is missing key `{key}`");
                };
                assert!(!value.trim().is_empty(), "empty `{code}` value for {key}");
                assert_eq!(
                    placeholders(english_value),
                    placeholders(value),
                    "placeholder mismatch for `{key}` in `{code}`"
                );
            }
        }
        for (code, catalog) in &catalogs[1..] {
            let extra: Vec<&str> = catalog
                .iter()
                .map(|(key, _)| key.as_str())
                .filter(|key| !english.iter().any(|(entry, _)| entry == key))
                .collect();
            assert!(
                extra.is_empty(),
                "locale `{code}` has keys missing from English: {extra:?}"
            );
        }
    }

    #[test]
    fn arabic_catalog_is_translated_into_arabic_script() {
        let catalogs = locale_catalogs();
        let english = &catalogs[0].1;
        let Some((_, arabic)) = catalogs.iter().find(|(code, _)| *code == "ar") else {
            panic!("Arabic locale catalog is missing");
        };
        for (key, value) in arabic {
            // Language names are written in their own scripts.
            if matches!(key.as_str(), "languages.en" | "languages.fr") {
                continue;
            }
            assert!(
                contains_arabic(value),
                "Arabic value for `{key}` has no Arabic script: {value:?}"
            );
            // Language names are autonyms and stay the same in every locale.
            if key == "languages.ar" {
                continue;
            }
            let english_value = english
                .iter()
                .find(|(entry, _)| entry == key)
                .map(|(_, value)| value);
            assert_ne!(
                english_value.map(String::as_str),
                Some(value.as_str()),
                "Arabic value for `{key}` is identical to English"
            );
        }
    }

    #[test]
    fn every_key_resolves_in_every_supported_language() {
        for (code, catalog) in locale_catalogs() {
            for (key, expected) in catalog {
                let actual = t!(key.as_str(), locale = code).to_string();
                assert_eq!(actual, expected, "key `{key}` in locale `{code}`");
            }
        }
    }

    #[test]
    fn arabic_uses_right_to_left_layout_and_others_left_to_right() {
        assert!(LayoutDirection::from_locale("ar").is_rtl());
        assert!(!LayoutDirection::from_locale("en").is_rtl());
        assert!(!LayoutDirection::from_locale("fr").is_rtl());
        for code in SUPPORTED_LANGUAGES {
            let direction = LayoutDirection::from_locale(code);
            assert_eq!(direction.is_rtl(), code == "ar");
        }
    }
}
