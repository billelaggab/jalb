//! Helpers for `ffmpeg`. `yt-dlp` calls `ffmpeg` itself for merging; Jalb
//! calls it directly for trimming and conversion.

use std::path::PathBuf;
use std::time::Duration;

use crate::tools::find_tool;

/// Locates `ffmpeg` in the local tools directory or on `PATH`.
pub fn find_ffmpeg() -> Option<PathBuf> {
    find_tool("ffmpeg")
}

/// Locates `ffprobe` in the local tools directory or on `PATH`.
pub fn find_ffprobe() -> Option<PathBuf> {
    find_tool("ffprobe")
}

/// One update parsed from `ffmpeg -progress pipe:1` output.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProgressUpdate {
    pub out_time: Option<Duration>,
    pub total_size: Option<u64>,
    /// Speed multiplier from a value such as `1.23x`.
    pub speed: Option<f64>,
    /// `true` when the `progress=end` line was seen.
    pub done: bool,
}

/// Parses one `key=value` line from `ffmpeg -progress pipe:1`.
///
/// Unknown keys yield `None`. `out_time_us` and `out_time_ms` are both in
/// microseconds in ffmpeg output.
pub fn parse_progress_line(line: &str) -> Option<ProgressUpdate> {
    let (key, value) = line.trim().split_once('=')?;
    let value = value.trim();
    let mut update = ProgressUpdate::default();
    match key {
        "out_time_us" | "out_time_ms" => {
            let micros: u64 = value.parse().ok()?;
            update.out_time = Some(Duration::from_micros(micros));
        }
        "total_size" => {
            let bytes: u64 = value.parse().ok()?;
            update.total_size = Some(bytes);
        }
        "speed" => {
            let speed = value.trim_end_matches('x').trim().parse::<f64>().ok()?;
            if speed.is_finite() && speed >= 0.0 {
                update.speed = Some(speed);
            }
        }
        "progress" => {
            update.done = value == "end";
        }
        _ => return None,
    }
    Some(update)
}

/// Merges a parsed update into the accumulated progress state.
pub fn apply_update(current: &mut ProgressUpdate, update: ProgressUpdate) {
    if update.out_time.is_some() {
        current.out_time = update.out_time;
    }
    if update.total_size.is_some() {
        current.total_size = update.total_size;
    }
    if update.speed.is_some() {
        current.speed = update.speed;
    }
    if update.done {
        current.done = true;
    }
}

/// Converts a progress state into a percentage when the total duration is
/// known.
pub fn percent(current: &ProgressUpdate, total_duration: Duration) -> Option<f32> {
    if total_duration.is_zero() {
        return None;
    }
    let elapsed = current.out_time?.as_secs_f64();
    Some((elapsed / total_duration.as_secs_f64()).clamp(0.0, 1.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_keys() {
        let mut state = ProgressUpdate::default();
        let update = parse_progress_line("out_time_us=1500000").expect("time");
        assert_eq!(update.out_time, Some(Duration::from_millis(1500)));
        apply_update(&mut state, update);

        let update = parse_progress_line("total_size=2048").expect("size");
        apply_update(&mut state, update);
        assert_eq!(state.total_size, Some(2048));

        let update = parse_progress_line("speed=1.25x").expect("speed");
        apply_update(&mut state, update);
        assert_eq!(state.speed, Some(1.25));

        assert!(parse_progress_line("progress=end").expect("end").done);
        assert!(parse_progress_line("progress=continue").is_some());
        assert_eq!(parse_progress_line("frame=12"), None);
        assert_eq!(parse_progress_line("out_time_us=bad"), None);
        assert_eq!(parse_progress_line("no equals"), None);
        assert_eq!(parse_progress_line("speed=N/A"), None);
    }

    #[test]
    fn percent_uses_total_duration() {
        let state = ProgressUpdate {
            out_time: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let value = percent(&state, Duration::from_secs(10)).expect("percent");
        assert!((value - 0.5).abs() < 1e-6);
        assert_eq!(percent(&state, Duration::ZERO), None);
        assert_eq!(
            percent(&ProgressUpdate::default(), Duration::from_secs(10)),
            None
        );
    }
}
