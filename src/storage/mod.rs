//! Persistence: settings files, application paths and the SQLite task store.

pub mod config;
pub mod db;

pub use config::{AppPaths, MAX_CONCURRENT_LIMIT, SUPPORTED_LANGUAGES, SUPPORTED_THEMES, Settings};
pub use db::{Database, DbError};
