//! Jalb: a fast, clear desktop downloader for videos, images and files.
//!
//! The crate is split into a UI-agnostic core (`core`, `engines`, `storage`,
//! `tools`) and the GPUI interface in the binary crate (`src/ui/`).

pub mod core;
pub mod engines;
pub mod storage;
pub mod tools;
