//! What clients are told about the yt-dlp work in flight, and the cancellation
//! that stops it. Kept in-process: clients re-sync from `init`.

use super::model::{DownloadKind, DownloadProgress, DownloadStatus};
use super::ytdlp::DownloadError;
use super::{AppState, now_f64};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time;
use tokio_util::sync::CancellationToken;

/// Reloading clients can still see the error.
const DOWNLOAD_ERROR_TTL_SECS: u64 = 60;

/// Keeps playlist-import entries out of the video ID keyspace.
const PLAYLIST_PROGRESS_PREFIX: &str = "list:";

pub(super) fn playlist_progress_key(list_id: &str) -> String {
    format!("{PLAYLIST_PROGRESS_PREFIX}{list_id}")
}

impl AppState {
    /// Mutate the progress map, broadcasting if `f` returns true. The payload
    /// is built under the lock so it cannot drift from the state.
    async fn update_downloads(
        &self,
        f: impl FnOnce(&mut HashMap<String, DownloadProgress>) -> bool,
    ) -> bool {
        let payload = {
            let mut downloads = self.downloads.lock().await;
            if !f(&mut downloads) {
                return false;
            }
            Self::downloads_payload(&downloads)
        };
        self.broadcast(json!({ "type": "downloads_update", "downloads": payload }));
        true
    }

    /// No-op if not found.
    async fn update_download(&self, video_id: &str, f: impl FnOnce(&mut DownloadProgress) -> bool) {
        self.update_downloads(|downloads| downloads.get_mut(video_id).is_some_and(f))
            .await;
    }

    /// Keep `work` on display under `key` while it runs, and for a while longer
    /// if it fails. A key a running job owns is left to that job.
    pub(super) async fn with_progress<T>(
        self: &Arc<Self>,
        key: &str,
        title: &str,
        work: impl Future<Output = Result<T, DownloadError>>,
    ) -> Result<T, DownloadError> {
        let started_at = now_f64();
        let owned = self
            .update_downloads(|downloads| insert_entry(downloads, key, title, started_at))
            .await;
        let result = work.await;
        if owned {
            match &result {
                Ok(_) | Err(DownloadError::Cancelled) => {
                    self.finish_download(key, started_at).await;
                }
                Err(e) => self.fail_download(key, started_at, &e.to_string()).await,
            }
        }
        result
    }

    /// Only a job that downloads advances past the metadata stage.
    pub(super) async fn set_download_meta(
        &self,
        video_id: &str,
        title: &str,
        skips_download: bool,
    ) {
        self.update_download(video_id, |d| {
            d.title = title.to_string();
            if !skips_download {
                d.status = DownloadStatus::Downloading;
            }
            true
        })
        .await;
    }

    /// Broadcasts only when the integer part changes. 100% leaves the
    /// post-processing.
    pub(super) async fn set_download_percent(&self, video_id: &str, percent: f64) {
        self.update_download(video_id, |d| {
            let before = d.percent as u64;
            d.percent = percent.clamp(0.0, 100.0);
            if d.percent >= 100.0 {
                d.status = DownloadStatus::Processing;
            }
            d.percent as u64 != before
        })
        .await;
    }

    async fn finish_download(&self, key: &str, started_at: f64) {
        self.update_downloads(|downloads| {
            owned_entry(downloads, key, started_at).is_some() && downloads.remove(key).is_some()
        })
        .await;
    }

    async fn fail_download(self: &Arc<Self>, key: &str, started_at: f64, error: &str) {
        let failed = self
            .update_downloads(|downloads| {
                let Some(entry) = owned_entry(downloads, key, started_at) else {
                    return false;
                };
                entry.status = DownloadStatus::Error;
                entry.error = Some(error.to_string());
                true
            })
            .await;
        if failed {
            self.expire_download_error(key, started_at);
        }
    }

    fn expire_download_error(self: &Arc<Self>, key: &str, started_at: f64) {
        let state = self.clone();
        let key = key.to_string();
        tokio::spawn(async move {
            time::sleep(time::Duration::from_secs(DOWNLOAD_ERROR_TTL_SECS)).await;
            state.finish_download(&key, started_at).await;
        });
    }

    /// Capture it before spawning, so a stop arriving right after still
    /// applies.
    pub async fn download_token(&self) -> CancellationToken {
        self.download_cancel.lock().await.clone()
    }

    pub async fn cancel_downloads(&self) {
        // Held until the map is cleared, so a download that already has the new
        // token keeps its entry.
        let mut token = self.download_cancel.lock().await;
        token.cancel();
        *token = CancellationToken::new();
        self.update_downloads(|downloads| {
            if downloads.is_empty() {
                return false;
            }
            downloads.clear();
            true
        })
        .await;
    }

    pub async fn downloads_json(&self) -> Value {
        Self::downloads_payload(&*self.downloads.lock().await)
    }

    fn downloads_payload(downloads: &HashMap<String, DownloadProgress>) -> Value {
        let mut list: Vec<&DownloadProgress> = downloads.values().collect();
        list.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
        json!(list)
    }
}

/// Returns whether an entry was inserted. A retry takes over a failed job's
/// leftover.
fn insert_entry(
    downloads: &mut HashMap<String, DownloadProgress>,
    key: &str,
    title: &str,
    started_at: f64,
) -> bool {
    let running = downloads
        .get(key)
        .is_some_and(|entry| !matches!(entry.status, DownloadStatus::Error));
    if running {
        return false;
    }
    downloads.insert(
        key.to_string(),
        DownloadProgress {
            id: key.to_string(),
            kind: if key.starts_with(PLAYLIST_PROGRESS_PREFIX) {
                DownloadKind::Playlist
            } else {
                DownloadKind::Video
            },
            title: title.to_string(),
            status: DownloadStatus::Metadata,
            percent: 0.0,
            error: None,
            started_at,
        },
    );
    true
}

fn owned_entry<'a>(
    downloads: &'a mut HashMap<String, DownloadProgress>,
    key: &str,
    started_at: f64,
) -> Option<&'a mut DownloadProgress> {
    downloads
        .get_mut(key)
        .filter(|entry| entry.started_at == started_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_with(key: &str, started_at: f64) -> HashMap<String, DownloadProgress> {
        let mut downloads = HashMap::new();
        assert!(insert_entry(&mut downloads, key, key, started_at));
        downloads
    }

    #[test]
    fn a_second_request_does_not_reset_the_job_on_display() {
        let mut downloads = map_with("vid", 100.0);
        let entry = downloads.get_mut("vid").unwrap();
        entry.status = DownloadStatus::Downloading;
        entry.percent = 42.0;

        assert!(!insert_entry(&mut downloads, "vid", "vid", 101.0));
        let entry = &downloads["vid"];
        assert_eq!(entry.percent, 42.0);
        assert_eq!(entry.started_at, 100.0);
    }

    #[test]
    fn a_retry_takes_over_what_a_failure_left_on_display() {
        let mut downloads = map_with("vid", 100.0);
        let entry = downloads.get_mut("vid").unwrap();
        entry.status = DownloadStatus::Error;
        entry.error = Some("boom".to_string());

        assert!(insert_entry(&mut downloads, "vid", "vid", 101.0));
        let entry = &downloads["vid"];
        assert_eq!(entry.started_at, 101.0);
        assert!(entry.error.is_none());
        // The failure's expiry now points at an entry that is not its own
        assert!(owned_entry(&mut downloads, "vid", 100.0).is_none());
    }

    #[test]
    fn a_playlist_import_is_told_apart_by_its_key() {
        let downloads = map_with(&playlist_progress_key("PL0123"), 100.0);
        let entry = downloads.values().next().unwrap();
        assert!(matches!(entry.kind, DownloadKind::Playlist));
        assert!(matches!(
            map_with("dQw4w9WgXcQ", 100.0)["dQw4w9WgXcQ"].kind,
            DownloadKind::Video
        ));
    }
}
