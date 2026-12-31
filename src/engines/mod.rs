//! Download engines. Each engine implements the [`Engine`] trait and is
//! selected at runtime based on the URL and task options.

pub mod ffmpeg;
pub mod gallery;
pub mod http;
pub mod process;
pub mod ytdlp;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::core::state::{EngineKind, MediaInfo, Options, Progress, Task, TaskError};

/// Events an engine reports while a download is running.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// A better title for the task was discovered.
    Title(String),
    /// Human-readable stage changed, for example `merge`.
    Stage(String),
    /// Progress snapshot.
    Progress(Progress),
}

/// A download backend.
#[async_trait]
pub trait Engine: Send + Sync {
    /// Which kind of engine this is.
    fn kind(&self) -> EngineKind;

    /// Applies the global speed limit in KiB/s. `0` means unlimited.
    fn set_speed_limit(&self, _kbps: u32) {}

    /// Reads metadata for `url`. Implementations must stop promptly when
    /// `cancel` fires.
    async fn probe(&self, url: &Url, cancel: &CancellationToken) -> Result<MediaInfo, TaskError>;

    /// Downloads the task and returns the final path.
    async fn download(
        &self,
        task: &Task,
        events: mpsc::UnboundedSender<EngineEvent>,
        cancel: CancellationToken,
    ) -> Result<PathBuf, TaskError>;

    /// Removes partial files left by a cancelled task.
    async fn cleanup_partials(&self, _task: &Task) {}
}

/// Registry holding one instance of each engine.
pub struct EngineRegistry {
    ytdlp: Arc<dyn Engine>,
    http: Arc<dyn Engine>,
    gallery: Arc<dyn Engine>,
}

impl EngineRegistry {
    pub fn new(ytdlp: Arc<dyn Engine>, http: Arc<dyn Engine>, gallery: Arc<dyn Engine>) -> Self {
        Self {
            ytdlp,
            http,
            gallery,
        }
    }

    /// Builds the default engines using the given temporary directory.
    pub fn production(temp_dir: PathBuf) -> Self {
        Self::new(
            Arc::new(ytdlp::YtDlpEngine::new(&temp_dir)),
            Arc::new(http::HttpEngine::new(&temp_dir)),
            Arc::new(gallery::GalleryDlEngine::new()),
        )
    }

    pub fn get(&self, kind: EngineKind) -> Arc<dyn Engine> {
        match kind {
            EngineKind::Ytdlp => Arc::clone(&self.ytdlp),
            EngineKind::Http => Arc::clone(&self.http),
            EngineKind::Gallery => Arc::clone(&self.gallery),
        }
    }

    /// Applies the speed limit to every engine.
    pub fn set_speed_limit(&self, kbps: u32) {
        self.ytdlp.set_speed_limit(kbps);
        self.http.set_speed_limit(kbps);
        self.gallery.set_speed_limit(kbps);
    }
}

/// Shared atomic speed limit used by engines that throttle transfers.
#[derive(Debug, Default)]
pub(crate) struct SpeedLimit {
    kbps: AtomicU32,
}

impl SpeedLimit {
    pub fn set(&self, kbps: u32) {
        self.kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn get(&self) -> u32 {
        self.kbps.load(Ordering::Relaxed)
    }
}

/// Hosts that are known to serve image galleries.
const GALLERY_HOSTS: &[&str] = &[
    "instagram.com",
    "pinterest.com",
    "pixiv.net",
    "danbooru.donmai.us",
    "gelbooru.com",
    "deviantart.com",
    "flickr.com",
    "tumblr.com",
    "imgur.com",
    "reddit.com",
];

/// File extensions that indicate a direct download.
const DIRECT_EXTENSIONS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "xz", "iso", "exe", "msi", "dmg", "pdf", "epub", "apk", "deb",
    "rpm", "png", "jpg", "jpeg", "webp", "gif", "mp3", "flac", "wav", "m4a", "mp4", "mkv", "webm",
    "mov", "avi",
];

/// Picks the engine that should handle `url` with `options`.
pub fn select_engine(url: &str, options: &Options) -> EngineKind {
    if let Some(engine) = options.engine {
        return engine;
    }
    let Ok(parsed) = Url::parse(url.trim()) else {
        return EngineKind::Ytdlp;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if GALLERY_HOSTS
        .iter()
        .any(|known| host == *known || host.ends_with(&format!(".{known}")))
    {
        return EngineKind::Gallery;
    }
    if let Some(ext) = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        && DIRECT_EXTENSIONS.contains(&ext.as_str())
    {
        return EngineKind::Http;
    }
    EngineKind::Ytdlp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_engine_by_host_extension_and_override() {
        assert_eq!(
            select_engine("https://example.com/watch?v=1", &Options::default()),
            EngineKind::Ytdlp
        );
        assert_eq!(
            select_engine("https://files.example.com/archive.zip", &Options::default()),
            EngineKind::Http
        );
        assert_eq!(
            select_engine(
                "https://cdn.example.com/photo.JPEG?size=large",
                &Options::default()
            ),
            EngineKind::Http
        );
        assert_eq!(
            select_engine("https://www.pinterest.com/pin/123/", &Options::default()),
            EngineKind::Gallery
        );
        assert_eq!(
            select_engine("https://pixiv.net/artworks/1", &Options::default()),
            EngineKind::Gallery
        );
        assert_eq!(
            select_engine("https://notpinterest.com/file", &Options::default()),
            EngineKind::Ytdlp
        );
        let forced = Options {
            engine: Some(EngineKind::Http),
            ..Default::default()
        };
        assert_eq!(
            select_engine("https://www.pinterest.com/pin/123/", &forced),
            EngineKind::Http
        );
    }
}
