use crate::core::state::{Options, Progress, Status, Task, TaskError, TaskId};
use crate::storage::Settings;

/// User intentions sent from the UI to the download manager.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Create a task in `Queued`.
    Add { url: String, options: Options },
    /// Stop the task and keep partial files.
    Pause(TaskId),
    /// Return a paused task to `Queued`.
    Resume(TaskId),
    /// Stop the task and delete partial files.
    Cancel(TaskId),
    /// Return a failed task to `Queued`.
    Retry(TaskId),
    /// Remove a finished task from history, keeping the file.
    Remove(TaskId),
    /// Replace the user settings; the manager persists them.
    UpdateSettings(Settings),
}

/// State changes sent from the download manager to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Full task list sent once when the manager starts.
    Snapshot(Vec<Task>),
    /// A task was created.
    Added(Task),
    /// Task metadata or output path changed (title, final path, reset progress).
    Updated(Task),
    /// State transition.
    StatusChanged(TaskId, Status),
    /// Throttled progress update.
    Progress(TaskId, Progress),
    /// Status is now `Failed`; `error` holds a code and details.
    Failed(TaskId, TaskError),
    /// Task left the list.
    Removed(TaskId),
    /// Settings were saved and applied.
    SettingsChanged(Settings),
}

/// Name of the engine-independent event channel item.
pub type EventSender = tokio::sync::mpsc::UnboundedSender<Event>;
/// Receiver half of the manager → UI event channel.
pub type EventReceiver = tokio::sync::mpsc::UnboundedReceiver<Event>;
/// Sender half of the UI → manager command channel.
pub type CommandSender = tokio::sync::mpsc::UnboundedSender<Command>;
/// Receiver half of the UI → manager command channel.
pub type CommandReceiver = tokio::sync::mpsc::UnboundedReceiver<Command>;
