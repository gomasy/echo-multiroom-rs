//! The background jobs that visit one video at a time.
//!
//! Only a real Stop all ends a job. A cancellation without one means that
//! single video dropped out, its track deleted mid-fetch.

use super::ytdlp::DownloadError;
use tokio_util::sync::CancellationToken;

/// What one successful visit did.
pub(crate) enum Visited {
    /// Counted towards the tally.
    Done,
    /// Nothing landed, and the visit has logged why.
    Skipped,
    /// Something the whole job depends on is gone.
    Stop(String),
}

pub(crate) struct VideoJob {
    /// For the log, e.g. `Playlist import 'Mix'`.
    label: String,
    /// e.g. `imported` in `(3/10 imported)`.
    counted: &'static str,
    /// Why one video can drop out, e.g. `deleted while downloading`.
    dropped: &'static str,
}

impl VideoJob {
    pub(crate) fn new(
        label: impl Into<String>,
        counted: &'static str,
        dropped: &'static str,
    ) -> Self {
        Self {
            label: label.into(),
            counted,
            dropped,
        }
    }

    /// Returns the tally, for the tests.
    ///
    /// The ID is handed over owned: an `AsyncFnMut` borrowing it makes the
    /// future higher-ranked, and `tokio::spawn` cannot prove it `Send`.
    pub(crate) async fn run<F, Fut>(
        self,
        video_ids: &[String],
        cancel: &CancellationToken,
        mut visit: F,
    ) -> usize
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<Visited, DownloadError>>,
    {
        let Self {
            label,
            counted,
            dropped,
        } = self;
        let total = video_ids.len();
        let mut done = 0usize;

        for video_id in video_ids {
            // Checked here too: a stop between two videos must not start
            // another yt-dlp run.
            if cancel.is_cancelled() {
                tracing::info!("{label} cancelled ({done}/{total} {counted})");
                return done;
            }
            match visit(video_id.clone()).await {
                Ok(Visited::Done) => done += 1,
                Ok(Visited::Skipped) => {}
                Ok(Visited::Stop(reason)) => {
                    tracing::info!("{label} stopped: {reason} ({done}/{total} {counted})");
                    return done;
                }
                Err(DownloadError::Cancelled) if cancel.is_cancelled() => {
                    tracing::info!("{label} cancelled ({done}/{total} {counted})");
                    return done;
                }
                Err(DownloadError::Cancelled) => {
                    tracing::info!("{label}: skipping {video_id}, {dropped}");
                }
                // The download progress already shows it to the user.
                Err(e) => tracing::warn!("{label}: skipping {video_id}: {e}"),
            }
        }
        tracing::info!("{label} finished ({done}/{total} {counted})");
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("video{i}")).collect()
    }

    fn job() -> VideoJob {
        VideoJob::new("Test job", "done", "deleted while fetching")
    }

    async fn run_recording<F, Fut>(
        video_ids: &[String],
        cancel: &CancellationToken,
        mut visit: F,
    ) -> (usize, Vec<String>)
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<Visited, DownloadError>>,
    {
        let seen = RefCell::new(Vec::new());
        let done = job()
            .run(video_ids, cancel, |id| {
                seen.borrow_mut().push(id.clone());
                visit(id)
            })
            .await;
        (done, seen.into_inner())
    }

    #[tokio::test]
    async fn one_video_failing_or_dropping_out_does_not_end_the_job() {
        for error in [
            || DownloadError::Cancelled,
            || DownloadError::Failed("no such video".to_string()),
        ] {
            let (done, seen) = run_recording(&ids(3), &CancellationToken::new(), |id| async move {
                if id == "video1" {
                    Err(error())
                } else {
                    Ok(Visited::Done)
                }
            })
            .await;
            assert_eq!(done, 2);
            assert_eq!(seen, ids(3));
        }
    }

    #[tokio::test]
    async fn a_real_stop_ends_the_job_at_once() {
        let cancel = CancellationToken::new();
        let (done, seen) = run_recording(&ids(4), &cancel, |id| {
            let cancel = cancel.clone();
            async move {
                if id == "video1" {
                    cancel.cancel();
                    return Err(DownloadError::Cancelled);
                }
                Ok(Visited::Done)
            }
        })
        .await;
        assert_eq!(done, 1);
        assert_eq!(seen, ids(2));
    }

    #[tokio::test]
    async fn a_stop_between_videos_buys_the_next_one_no_fetch() {
        let cancel = CancellationToken::new();
        let (done, seen) = run_recording(&ids(4), &cancel, |id| {
            let cancel = cancel.clone();
            async move {
                if id == "video0" {
                    cancel.cancel();
                }
                Ok(Visited::Done)
            }
        })
        .await;
        assert_eq!(done, 1);
        assert_eq!(seen, ids(1));
    }

    #[tokio::test]
    async fn losing_what_the_job_fills_stops_it() {
        let (done, seen) = run_recording(&ids(4), &CancellationToken::new(), |id| async move {
            if id == "video2" {
                Ok(Visited::Stop("the playlist was deleted".to_string()))
            } else {
                Ok(Visited::Done)
            }
        })
        .await;
        assert_eq!(done, 2);
        assert_eq!(seen, ids(3));
    }
}
