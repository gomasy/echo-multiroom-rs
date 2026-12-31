//! Rebuilding a downloaded file's container.
//!
//! yt-dlp leaves the DASH fragments of a finished live stream unmerged, under a
//! header indexing none of the audio. ffmpeg reads them all, but an Echo trusts
//! the header and reports a multi-hour archive as nearly finished minutes in.

use super::ytdlp::{DownloadError, abort_reader, spawn_reader, stderr_snippet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Priming and a trailing partial frame move a length by milliseconds.
const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// A fraction, as the site's duration is only roughly comparable.
const MIN_READABLE_FRACTION: f64 = 0.9;

/// Rewrite `path`'s container in place, leaving the encoded audio untouched.
/// Best effort: on any failure or loss of audio the file stays as it was.
/// `reported_secs` is the site's duration, zero when unknown.
pub(crate) async fn rebuild_container(path: &Path, reported_secs: u64, cancel: &CancellationToken) {
    let Some(rebuilt) = rebuilt_path(path) else {
        tracing::warn!("Skipping container rebuild: bad path {}", path.display());
        return;
    };
    if !rebuild_into_place(path, &rebuilt, reported_secs, cancel).await {
        let _ = tokio::fs::remove_file(&rebuilt).await;
    }
}

/// Returns whether `rebuilt` was installed as `path`.
async fn rebuild_into_place(
    path: &Path,
    rebuilt: &Path,
    reported_secs: u64,
    cancel: &CancellationToken,
) -> bool {
    let Some(readable) = readable_duration(path).await else {
        tracing::warn!("Skipping container rebuild: cannot read {}", path.display());
        return false;
    };
    if !download_is_whole(readable, reported_secs) {
        tracing::warn!(
            "Skipping container rebuild: only {readable:.0}s of the {reported_secs}s the \
             site reports is readable: {}",
            path.display()
        );
        return false;
    }

    match stream_copy(path, rebuilt, cancel).await {
        Ok(()) => {}
        Err(DownloadError::Cancelled) => return false,
        Err(e) => {
            tracing::warn!("Container rebuild failed for {}: {e}", path.display());
            return false;
        }
    }

    let rebuilt_secs = readable_duration(rebuilt).await;
    if !rebuild_keeps_all_audio(readable, rebuilt_secs) {
        tracing::warn!(
            "Discarding rebuilt container: {} of the downloaded {readable:.0}s: {}",
            rebuilt_secs.map_or_else(|| "nothing readable".to_string(), |s| format!("{s:.0}s")),
            path.display()
        );
        return false;
    }

    if let Err(e) = tokio::fs::rename(rebuilt, path).await {
        tracing::warn!(
            "Failed to install rebuilt container {}: {e}",
            path.display()
        );
        return false;
    }
    true
}

/// If not, a rebuild would keep only the part ffmpeg can read.
fn download_is_whole(readable: f64, reported_secs: u64) -> bool {
    reported_secs == 0 || readable >= reported_secs as f64 * MIN_READABLE_FRACTION
}

fn rebuild_keeps_all_audio(readable: f64, rebuilt_secs: Option<f64>) -> bool {
    rebuilt_secs.is_some_and(|secs| secs >= readable - DURATION_TOLERANCE_SECS)
}

/// Prefixed, as ffmpeg picks its muxer from the extension.
fn rebuilt_path(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    Some(path.with_file_name(format!("rebuilt-{name}")))
}

async fn stream_copy(
    input: &Path,
    output: &Path,
    cancel: &CancellationToken,
) -> Result<(), DownloadError> {
    let mut args: Vec<OsString> = vec!["-i".into(), input.into()];
    // +faststart puts the index first, so an Echo can start from its first
    // range request.
    args.extend(["-map", "0:a:0", "-c:a", "copy", "-movflags", "+faststart"].map(Into::into));
    args.push(output.into());
    run_ffmpeg(args, cancel).await
}

pub(super) async fn run_ffmpeg(
    args: Vec<OsString>,
    cancel: &CancellationToken,
) -> Result<(), DownloadError> {
    DownloadError::check(cancel)?;
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Failed to run ffmpeg: {e}"))?;

    let stderr = child.stderr.take().map(spawn_reader);
    let status = tokio::select! {
        result = child.wait() => result.map_err(|e| format!("Failed to wait for ffmpeg: {e}"))?,
        _ = cancel.cancelled() => {
            // ffmpeg must be gone before the caller deletes its output.
            if let Err(e) = child.start_kill() {
                tracing::warn!("Failed to kill ffmpeg process: {e}");
            }
            if let Err(e) = child.wait().await {
                tracing::warn!("Failed to reap ffmpeg process: {e}");
            }
            abort_reader(stderr);
            return Err(DownloadError::Cancelled);
        }
    };
    if !status.success() {
        return Err(DownloadError::Failed(format!(
            "ffmpeg failed: {}",
            stderr_snippet(stderr).await
        )));
    }
    Ok(())
}

/// What ffmpeg can read, not what the header claims.
async fn readable_duration(path: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // parse accepts "inf" and "nan".
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
}

#[cfg(test)]
mod tests {
    use super::{download_is_whole, rebuild_keeps_all_audio};

    #[test]
    fn a_download_ffmpeg_reads_short_of_is_left_alone() {
        assert!(download_is_whole(600.02, 600));
        assert!(download_is_whole(599.8, 600));
        assert!(download_is_whole(588.0, 600));
        assert!(!download_is_whole(10.0, 600));
        assert!(download_is_whole(10.0, 0));
    }

    #[test]
    fn a_rebuild_is_kept_only_while_it_holds_what_the_download_did() {
        assert!(rebuild_keeps_all_audio(600.0, Some(600.02)));
        assert!(rebuild_keeps_all_audio(600.0, Some(599.8)));
        // Dropping an edit list adds priming back
        assert!(rebuild_keeps_all_audio(600.0, Some(700.0)));
        assert!(!rebuild_keeps_all_audio(600.0, Some(10.0)));
        assert!(!rebuild_keeps_all_audio(600.0, None));
    }
}
