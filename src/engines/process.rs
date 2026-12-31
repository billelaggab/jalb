//! Shared helper for running external tools without a shell.
//!
//! Every process is placed in a Job Object on Windows and a process group on
//! Unix so pausing or cancelling terminates the whole tree.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

#[cfg(not(windows))]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{ChildWrapper, CommandWrap, JobObject, KillOnDrop};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Largest number of stderr lines kept for error reporting.
const STDERR_TAIL_LIMIT: usize = 40;
/// How long to wait for remaining output after the process exits or is killed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// One line read from a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamLine {
    Stdout(String),
    Stderr(String),
}

impl StreamLine {
    pub fn text(&self) -> &str {
        match self {
            StreamLine::Stdout(text) | StreamLine::Stderr(text) => text,
        }
    }
}

/// Result of a streamed process run.
#[derive(Debug, Clone)]
pub struct ProcessOutcome {
    /// Exit status, or `None` when the process was cancelled.
    pub status: Option<ExitStatus>,
    pub cancelled: bool,
    /// Last lines written to stderr.
    pub stderr_tail: Vec<String>,
}

impl ProcessOutcome {
    pub fn success(&self) -> bool {
        self.status.map(|status| status.success()).unwrap_or(false)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.status.and_then(|status| status.code())
    }
}

/// Spawns a program with piped stdout/stderr and no stdin.
///
/// Arguments are passed as a list and never through a shell.
pub fn spawn_process(program: &Path, args: &[String]) -> io::Result<Box<dyn ChildWrapper>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: do not flash a console window for the child.
        command.creation_flags(0x0800_0000);
    }
    let mut wrap = CommandWrap::from(command);
    #[cfg(windows)]
    wrap.wrap(JobObject);
    #[cfg(not(windows))]
    wrap.wrap(ProcessGroup::leader());
    wrap.wrap(KillOnDrop);
    wrap.spawn()
}

/// Reads stdout and stderr in parallel until the process exits or `cancel`
/// fires, calling `on_line` for every line.
pub async fn run_streaming<F>(
    mut child: Box<dyn ChildWrapper>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    cancel: &CancellationToken,
    mut on_line: F,
) -> io::Result<ProcessOutcome>
where
    F: FnMut(StreamLine) + Send,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<StreamLine>();
    let mut readers: Vec<JoinHandle<()>> = Vec::new();
    if let Some(stdout) = stdout {
        readers.push(spawn_reader(stdout, true, tx.clone()));
    }
    if let Some(stderr) = stderr {
        readers.push(spawn_reader(stderr, false, tx.clone()));
    }
    drop(tx);

    let mut stderr_tail: Vec<String> = Vec::new();

    let wait_result = {
        let wait = child.wait();
        tokio::pin!(wait);
        loop {
            tokio::select! {
                biased;
                result = &mut wait => break result.map(Some),
                _ = cancel.cancelled() => break Ok(None),
                line = rx.recv() => {
                    if let Some(line) = line {
                        record_line(line, &mut stderr_tail, &mut on_line);
                    }
                }
            }
        }
    };

    let outcome = match wait_result? {
        Some(status) => {
            drain_lines(&mut rx, &mut stderr_tail, &mut on_line).await;
            ProcessOutcome {
                status: Some(status),
                cancelled: false,
                stderr_tail,
            }
        }
        None => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            drain_lines(&mut rx, &mut stderr_tail, &mut on_line).await;
            ProcessOutcome {
                status: None,
                cancelled: true,
                stderr_tail,
            }
        }
    };

    for reader in readers {
        reader.abort();
    }
    Ok(outcome)
}

fn record_line<F>(line: StreamLine, stderr_tail: &mut Vec<String>, on_line: &mut F)
where
    F: FnMut(StreamLine),
{
    if let StreamLine::Stderr(text) = &line {
        if stderr_tail.len() >= STDERR_TAIL_LIMIT {
            stderr_tail.remove(0);
        }
        stderr_tail.push(text.clone());
    }
    on_line(line);
}

async fn drain_lines<F>(
    rx: &mut mpsc::UnboundedReceiver<StreamLine>,
    stderr_tail: &mut Vec<String>,
    on_line: &mut F,
) where
    F: FnMut(StreamLine),
{
    let drain = async {
        while let Some(line) = rx.recv().await {
            record_line(line, stderr_tail, on_line);
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain).await;
}

fn spawn_reader<R>(
    reader: R,
    is_stdout: bool,
    tx: mpsc::UnboundedSender<StreamLine>,
) -> JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buf);
                    let text = text.trim_end_matches(['\r', '\n']).to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let line = if is_stdout {
                        StreamLine::Stdout(text)
                    } else {
                        StreamLine::Stderr(text)
                    };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
}

/// Runs a program to completion and returns its exit status and stderr tail,
/// used for short-lived commands such as `yt-dlp -J`.
pub async fn run_to_completion(
    program: &Path,
    args: &[String],
    cancel: &CancellationToken,
) -> io::Result<(ProcessOutcome, Vec<String>)> {
    let mut child = spawn_process(program, args)?;
    let stdout = child.stdout().take();
    let stderr = child.stderr().take();
    let mut stdout_lines = Vec::new();
    let outcome = run_streaming(child, stdout, stderr, cancel, |line| {
        if let StreamLine::Stdout(text) = line {
            stdout_lines.push(text);
        }
    })
    .await?;
    Ok((outcome, stdout_lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_stops_long_process() {
        // Use the platform shell only in tests, with a list of arguments.
        #[cfg(windows)]
        let (program, args) = (
            std::path::PathBuf::from("cmd"),
            vec!["/C".to_string(), "ping -n 30 127.0.0.1 > nul".to_string()],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            std::path::PathBuf::from("sh"),
            vec!["-c".to_string(), "sleep 30".to_string()],
        );

        let mut child = spawn_process(&program, &args).expect("spawn helper");
        let stdout = child.stdout().take();
        let stderr = child.stderr().take();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            trigger.cancel();
        });
        let outcome = run_streaming(child, stdout, stderr, &cancel, |_| {})
            .await
            .expect("run helper");
        assert!(outcome.cancelled);
        assert!(outcome.status.is_none());
    }

    #[tokio::test]
    async fn captures_output_and_stderr_tail() {
        #[cfg(windows)]
        let (program, args) = (
            std::path::PathBuf::from("cmd"),
            vec![
                "/C".to_string(),
                "echo out-line & echo err-line 1>&2".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            std::path::PathBuf::from("sh"),
            vec![
                "-c".to_string(),
                "echo out-line; echo err-line 1>&2".to_string(),
            ],
        );
        let mut child = spawn_process(&program, &args).expect("spawn helper");
        let stdout = child.stdout().take();
        let stderr = child.stderr().take();
        let cancel = CancellationToken::new();
        let mut lines = Vec::new();
        let outcome = run_streaming(child, stdout, stderr, &cancel, |line| {
            lines.push(line.text().to_string());
        })
        .await
        .expect("run helper");
        assert!(!outcome.cancelled);
        assert!(outcome.status.is_some());
        assert!(lines.iter().any(|l| l.contains("out-line")));
        assert!(outcome.stderr_tail.iter().any(|l| l.contains("err-line")));
    }

    #[tokio::test]
    async fn missing_program_returns_error() {
        let result = run_to_completion(
            Path::new("jalb-definitely-missing-program-xyz"),
            &[],
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_err());
    }
}
