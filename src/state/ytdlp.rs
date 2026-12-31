//! Running yt-dlp. Every invocation goes through here.

use serde_json::Value;
use std::process::Stdio;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time;
use tokio_util::sync::CancellationToken;

const METADATA_TIMEOUT_SECS: u64 = 30;
/// Descendants can inherit the pipes and hold them open after yt-dlp exits.
const OUTPUT_DRAIN_GRACE_SECS: u64 = 5;
/// Time to exit cleanly before SIGKILL.
const PROCESS_TERMINATE_GRACE_MILLIS: u64 = 500;
pub(crate) const PROGRESS_PREFIX: &str = "__progress__ ";

#[derive(Debug)]
pub enum DownloadError {
    Cancelled,
    Failed(String),
}

impl DownloadError {
    pub(crate) fn check(cancel: &CancellationToken) -> Result<(), Self> {
        if cancel.is_cancelled() {
            Err(Self::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn context(self, context: &str) -> Self {
        match self {
            Self::Cancelled => Self::Cancelled,
            Self::Failed(message) => Self::Failed(format!("{context}: {message}")),
        }
    }
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Download cancelled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<String> for DownloadError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for DownloadError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_string())
    }
}

fn snippet(s: &str) -> String {
    s.chars().take(300).collect()
}

/// Drained, trimmed and bounded for an error message.
pub(crate) async fn stderr_snippet(task: Option<tokio::task::JoinHandle<Vec<u8>>>) -> String {
    let buf = match task {
        Some(task) => drain_output(task).await.unwrap_or_default(),
        None => Vec::new(),
    };
    snippet(String::from_utf8_lossy(&buf).trim())
}

/// None for non-progress lines and non-finite values, which JSON cannot carry.
pub(crate) fn parse_progress_percent(line: &str) -> Option<f64> {
    let rest = line.strip_prefix(PROGRESS_PREFIX)?;
    rest.trim()
        .strip_suffix('%')?
        .trim()
        .parse()
        .ok()
        .filter(|p: &f64| p.is_finite())
}

/// stdout on success within the timeout, else a message with a stderr snippet.
pub async fn run_yt_dlp(args: &[&str], timeout: time::Duration) -> Result<Vec<u8>, String> {
    run_yt_dlp_cancellable(args, timeout, None)
        .await
        .map_err(|e| e.to_string())
}

pub(crate) async fn run_yt_dlp_cancellable(
    args: &[&str],
    timeout: time::Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, DownloadError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DownloadError::Cancelled);
    }
    let mut child = spawn_yt_dlp(args).map_err(|e| format!("Failed to run yt-dlp: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or("Failed to capture yt-dlp stdout")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Failed to capture yt-dlp stderr")?;
    let stdout_task = spawn_reader(stdout);
    let stderr_task = spawn_reader(stderr);

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }
    let outcome = tokio::select! {
        result = time::timeout(timeout, child.wait()) => match result {
            Ok(status) => WaitOutcome::Exited(status),
            Err(_) => WaitOutcome::TimedOut,
        },
        _ = wait_for_cancellation(cancel) => WaitOutcome::Cancelled,
    };
    let status = match outcome {
        WaitOutcome::Exited(result) => {
            result.map_err(|e| format!("Failed to wait for yt-dlp: {e}"))?
        }
        // Abandon the pipes: a descendant that inherited them can delay EOF
        // indefinitely.
        stopped => {
            stop_yt_dlp(&mut child).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(match stopped {
                WaitOutcome::TimedOut => "yt-dlp timed out".into(),
                _ => DownloadError::Cancelled,
            });
        }
    };
    let Some(stdout) = drain_output(stdout_task).await else {
        stderr_task.abort();
        return Err("yt-dlp output drain timed out".into());
    };
    let stderr = drain_output(stderr_task).await.unwrap_or_default();

    if !status.success() {
        return Err(DownloadError::Failed(format!(
            "yt-dlp failed: {}",
            snippet(&String::from_utf8_lossy(&stderr))
        )));
    }
    Ok(stdout)
}

/// Spawned in its own process group, so that signals also reach the ffmpeg it
/// starts.
pub(crate) fn spawn_yt_dlp<I, S>(args: I) -> std::io::Result<tokio::process::Child>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    Command::new("yt-dlp")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
}

async fn wait_for_cancellation(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn signal_yt_dlp_group(pid: u32, signal: libc::c_int) {
    // The group ID is yt-dlp's PID; a negative target signals the group.
    let result = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            tracing::warn!("Failed to signal yt-dlp process group {pid}: {error}");
        }
    }
}

pub(crate) async fn stop_yt_dlp(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        signal_yt_dlp_group(pid, libc::SIGTERM);
        // Not reaped during the grace period: the reserved PID keeps SIGKILL
        // from reaching a recycled group.
        time::sleep(time::Duration::from_millis(PROCESS_TERMINATE_GRACE_MILLIS)).await;
        signal_yt_dlp_group(pid, libc::SIGKILL);
    } else if let Err(e) = child.start_kill() {
        tracing::warn!("Failed to kill yt-dlp process: {e}");
    }
    if let Err(e) = child.wait().await {
        tracing::warn!("Failed to reap yt-dlp process: {e}");
    }
}

pub(crate) fn abort_reader(task: Option<tokio::task::JoinHandle<Vec<u8>>>) {
    if let Some(task) = task {
        task.abort();
    }
}

/// On its own task, so a chatty child never blocks on a full pipe.
pub(crate) fn spawn_reader<R>(mut pipe: R) -> tokio::task::JoinHandle<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf).await;
        buf
    })
}

async fn drain_output(mut task: tokio::task::JoinHandle<Vec<u8>>) -> Option<Vec<u8>> {
    let grace = time::Duration::from_secs(OUTPUT_DRAIN_GRACE_SECS);
    match time::timeout(grace, &mut task).await {
        Ok(joined) => Some(joined.unwrap_or_default()),
        Err(_) => {
            task.abort();
            None
        }
    }
}

pub(crate) async fn fetch_metadata(
    url: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Value, DownloadError> {
    // Upcoming streams have no formats; keep their metadata instead of erroring.
    let stdout = run_yt_dlp_cancellable(
        &[
            "--dump-json",
            "--no-download",
            "--no-playlist",
            "--ignore-no-formats-error",
            url,
        ],
        time::Duration::from_secs(METADATA_TIMEOUT_SECS),
        cancel,
    )
    .await
    .map_err(|e| e.context("Failed to fetch metadata"))?;

    Ok(serde_json::from_slice(&stdout).map_err(|e| format!("Failed to parse metadata: {e}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress_percent(&format!("{PROGRESS_PREFIX} 23.4%")),
            Some(23.4)
        );
        assert_eq!(
            parse_progress_percent(&format!("{PROGRESS_PREFIX}100.0%")),
            Some(100.0)
        );
        assert_eq!(
            parse_progress_percent(&format!("{PROGRESS_PREFIX}N/A")),
            None
        );
        assert_eq!(
            parse_progress_percent("[download] Destination: x.m4a"),
            None
        );
        assert_eq!(
            parse_progress_percent(&format!("{PROGRESS_PREFIX}nan%")),
            None
        );
        assert_eq!(
            parse_progress_percent(&format!("{PROGRESS_PREFIX}inf%")),
            None
        );
    }

    #[test]
    fn adding_context_leaves_cancellation_recognizable() {
        let cancelled = DownloadError::Cancelled.context("Failed to expand playlist");
        assert!(matches!(cancelled, DownloadError::Cancelled));

        let failed =
            DownloadError::Failed("no such video".to_string()).context("Failed to expand playlist");
        assert_eq!(
            failed.to_string(),
            "Failed to expand playlist: no such video"
        );
    }

    #[tokio::test]
    async fn stopping_yt_dlp_terminates_its_process_group() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();

        stop_yt_dlp(&mut child).await;

        assert!(child.try_wait().unwrap().is_some());
        let result = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
