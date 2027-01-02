//! Helpers for locating and managing external tools
//! (`yt-dlp`, `ffmpeg`, `gallery-dl`).

use std::env;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::storage::AppPaths;

pub mod update;

pub use update::{
    CachedRelease, ToolConfig, ToolDownloadProgress, ToolSources, detect_tool, detect_version,
    download_and_install, fetch_latest_release, load_cached_release, normalize_version,
    remote_is_newer,
};

/// Directory where Jalb looks for bundled or user-installed tools.
pub fn local_tools_dir() -> PathBuf {
    AppPaths::resolve().tools_dir()
}

/// Locates a program by name in the local tools directory and then on `PATH`.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    find_program(name, &[local_tools_dir()])
}

/// Locates a program in the given directories first, then on `PATH`.
/// On Windows the `PATHEXT` extensions are tried.
pub fn find_program(name: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
    find_in_dirs(name, extra_dirs).or_else(|| {
        let candidate_names = executable_names(name);
        find_in_path(&candidate_names)
    })
}

/// Locates a program only in the given directories, never on `PATH`.
pub fn find_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let candidate_names = executable_names(name);
    for dir in dirs {
        for candidate in &candidate_names {
            let path = dir.join(candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn find_in_path(candidate_names: &[String]) -> Option<PathBuf> {
    for dir in path_entries() {
        for candidate in candidate_names {
            let path = dir.join(candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

/// PATH entries visible to the process, plus fresh entries from the Windows
/// registry so tools installed after the process started are still found.
fn path_entries() -> Vec<PathBuf> {
    let process = env::var_os("PATH")
        .map(|value| env::split_paths(&value).collect())
        .unwrap_or_default();
    #[cfg(windows)]
    {
        merge_path_entries(process, windows_registry_path())
    }
    #[cfg(not(windows))]
    {
        process
    }
}

fn merge_path_entries(primary: Vec<PathBuf>, extra: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = primary;
    for dir in extra {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if !dirs.iter().any(|existing| same_path(existing, &dir)) {
            dirs.push(dir);
        }
    }
    dirs
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Reads the machine and user `Path` values from the Windows registry.
#[cfg(windows)]
fn windows_registry_path() -> Vec<PathBuf> {
    const HKEY_CURRENT_USER: *mut std::ffi::c_void = 0x8000_0001usize as *mut std::ffi::c_void;
    const HKEY_LOCAL_MACHINE: *mut std::ffi::c_void = 0x8000_0002usize as *mut std::ffi::c_void;
    const KEYS: [(*mut std::ffi::c_void, &str); 2] = [
        (HKEY_CURRENT_USER, "Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ];

    let mut dirs = Vec::new();
    for (hive, subkey) in KEYS {
        if let Some(value) = windows_reg::read_string(hive, subkey, "Path") {
            dirs.extend(env::split_paths(&value));
        }
    }
    dirs
}

/// Minimal safe wrapper around `RegGetValueW` for reading string values.
#[cfg(windows)]
mod windows_reg {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;

    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_EXPAND_SZ: u32 = 0x0000_0004;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: *mut c_void,
            lpsubkey: *const u16,
            lpvalue: *const u16,
            dwflags: u32,
            pdwtype: *mut u32,
            pvdata: *mut c_void,
            pcbdata: *mut u32,
        ) -> i32;
    }

    pub fn read_string(hive: *mut c_void, subkey: &str, value: &str) -> Option<OsString> {
        let subkey = to_wide(subkey);
        let value = to_wide(value);
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;

        let mut size: u32 = 0;
        // SAFETY: The pointers are valid and null data with a size pointer asks
        // the API for the required buffer size only.
        let status = unsafe {
            RegGetValueW(
                hive,
                subkey.as_ptr(),
                value.as_ptr(),
                flags,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        if status != 0 || size == 0 {
            return None;
        }

        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: `buffer` has room for `size` bytes as returned by the first
        // call, and both strings are null-terminated UTF-16.
        let status = unsafe {
            RegGetValueW(
                hive,
                subkey.as_ptr(),
                value.as_ptr(),
                flags,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != 0 {
            return None;
        }
        let len = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        Some(OsString::from_wide(&buffer[..len]))
    }

    fn to_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

fn is_executable_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

fn executable_names(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if Path::new(name).extension().is_some() {
            return vec![name.to_string()];
        }
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut names = Vec::new();
        for ext in pathext.split(';').filter(|ext| !ext.trim().is_empty()) {
            names.push(format!("{name}{}", ext.trim().to_ascii_lowercase()));
        }
        if names.is_empty() {
            names.push(format!("{name}.exe"));
        }
        names
    }
    #[cfg(not(windows))]
    {
        vec![name.to_string()]
    }
}

/// External tools known to Jalb.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolKind {
    YtDlp,
    Ffmpeg,
    GalleryDl,
}

impl ToolKind {
    /// All tools shown in settings, in display order.
    pub const ALL: [ToolKind; 3] = [ToolKind::YtDlp, ToolKind::Ffmpeg, ToolKind::GalleryDl];

    /// Stable identifier used in cache files and logs.
    pub fn id(self) -> &'static str {
        match self {
            ToolKind::YtDlp => "yt-dlp",
            ToolKind::Ffmpeg => "ffmpeg",
            ToolKind::GalleryDl => "gallery-dl",
        }
    }

    /// File name inside the local tools directory for this platform.
    pub fn binary_name(self) -> &'static str {
        #[cfg(windows)]
        {
            match self {
                ToolKind::YtDlp => "yt-dlp.exe",
                ToolKind::Ffmpeg => "ffmpeg.exe",
                ToolKind::GalleryDl => "gallery-dl.exe",
            }
        }
        #[cfg(not(windows))]
        {
            match self {
                ToolKind::YtDlp => "yt-dlp",
                ToolKind::Ffmpeg => "ffmpeg",
                ToolKind::GalleryDl => "gallery-dl",
            }
        }
    }

    /// Whether Jalb downloads and updates this tool itself.
    pub fn is_managed(self) -> bool {
        matches!(self, ToolKind::YtDlp | ToolKind::GalleryDl)
    }
}

/// State of one external tool as reported by the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolState {
    /// Detection has not finished yet.
    Detecting,
    /// The tool was not found.
    Missing,
    /// The tool is available.
    Ready,
    /// A check found no newer official release.
    UpToDate,
    /// Release metadata is being fetched.
    Checking,
    /// The official asset is being downloaded.
    Downloading {
        done_bytes: u64,
        total_bytes: Option<u64>,
    },
    /// The downloaded file is being hashed before installation.
    Verifying,
    /// The last install or update failed; a previous version, if any, is kept.
    Failed(crate::core::state::TaskError),
}

/// Everything the UI shows about one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub kind: ToolKind,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    pub state: ToolState,
}

impl ToolInfo {
    pub fn detecting(kind: ToolKind) -> Self {
        Self {
            kind,
            path: None,
            version: None,
            state: ToolState::Detecting,
        }
    }
}

/// Snapshot of all external tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStatus {
    pub yt_dlp: ToolInfo,
    pub ffmpeg: ToolInfo,
    pub gallery_dl: ToolInfo,
}

impl Default for ToolStatus {
    fn default() -> Self {
        Self {
            yt_dlp: ToolInfo::detecting(ToolKind::YtDlp),
            ffmpeg: ToolInfo::detecting(ToolKind::Ffmpeg),
            gallery_dl: ToolInfo::detecting(ToolKind::GalleryDl),
        }
    }
}

impl ToolStatus {
    pub fn get(&self, kind: ToolKind) -> &ToolInfo {
        match kind {
            ToolKind::YtDlp => &self.yt_dlp,
            ToolKind::Ffmpeg => &self.ffmpeg,
            ToolKind::GalleryDl => &self.gallery_dl,
        }
    }

    pub fn get_mut(&mut self, kind: ToolKind) -> &mut ToolInfo {
        match kind {
            ToolKind::YtDlp => &mut self.yt_dlp,
            ToolKind::Ffmpeg => &mut self.ffmpeg,
            ToolKind::GalleryDl => &mut self.gallery_dl,
        }
    }

    pub fn set(&mut self, info: ToolInfo) {
        let kind = info.kind;
        *self.get_mut(kind) = info;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = env::temp_dir().join(format!(
            "jalb-tools-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[cfg(windows)]
    fn tool_file_name(stem: &str) -> String {
        format!("{stem}.exe")
    }

    #[cfg(not(windows))]
    fn tool_file_name(stem: &str) -> String {
        stem.to_string()
    }

    #[test]
    fn finds_program_in_extra_directory() {
        let dir = temp_dir("extra");
        let stem = format!("jalb-test-tool-{}", std::process::id());
        let file = dir.join(tool_file_name(&stem));
        fs::write(&file, b"fake").expect("write fake tool");

        let found = find_program(&stem, std::slice::from_ref(&dir));
        assert_eq!(found, Some(file));
        assert_eq!(find_program("jalb-missing-tool-xyz", &[dir]), None);
    }

    #[test]
    fn merges_path_entries_and_skips_duplicates() {
        let primary = vec![PathBuf::from("/usr/bin")];
        let extra = vec![
            PathBuf::from("/usr/bin"),
            PathBuf::new(),
            PathBuf::from("/opt/tools"),
        ];
        assert_eq!(
            merge_path_entries(primary, extra),
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/opt/tools")]
        );
    }

    #[cfg(windows)]
    #[test]
    fn reads_registry_path_on_windows() {
        let entries = windows_registry_path();
        assert!(entries.iter().any(|dir| {
            dir.to_string_lossy()
                .to_ascii_lowercase()
                .contains("system32")
        }));
    }

    #[test]
    fn executable_names_include_extension_on_windows() {
        let stem = format!("jalb-name-test-{}", std::process::id());
        let names = executable_names(&stem);
        assert!(!names.is_empty());
        #[cfg(windows)]
        assert!(names.iter().all(|name| name.len() > stem.len()));
        #[cfg(not(windows))]
        assert_eq!(names, vec![stem]);
    }
}
