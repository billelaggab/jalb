//! Task management core. Must not depend on GPUI or any UI type.

pub mod events;
pub mod manager;
pub mod state;

pub use events::{Command, CommandReceiver, CommandSender, Event, EventReceiver, EventSender};
pub use manager::{ManagerHandle, spawn_manager};
pub use state::{
    EngineKind, ErrorCode, FormatInfo, MediaInfo, Options, Progress, Status, Task, TaskError,
    TaskId, parse_http_url,
};
