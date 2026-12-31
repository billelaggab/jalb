//! Helpers for locating external tools (`yt-dlp`, `ffmpeg`, `gallery-dl`).

use std::env;
use std::path::{Path, PathBuf};

use crate::storage::AppPaths;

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
    let candidate_names = executable_names(name);

    for dir in extra_dirs {
        for candidate in &candidate_names {
            let path = dir.join(candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }

    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for candidate in &candidate_names {
            let path = dir.join(candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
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

/// Which external tools were found on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolStatus {
    pub yt_dlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub gallery_dl: Option<PathBuf>,
}

impl ToolStatus {
    pub fn detect() -> Self {
        Self {
            yt_dlp: find_tool("yt-dlp"),
            ffmpeg: find_tool("ffmpeg"),
            gallery_dl: find_tool("gallery-dl"),
        }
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
