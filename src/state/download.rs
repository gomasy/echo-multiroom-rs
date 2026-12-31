//! Downloading audio with yt-dlp, and refreshing a registered track's metadata.
//!
//! A download is only published into the cache once complete, so a failure or a
//! stop never leaves a partial file where it could be served.

use super::job::{VideoJob, Visited};
use super::model::AudioTrack;
use super::remux::rebuild_container;
use super::warn_redis;
use super::ytdlp::{
    DownloadError, PROGRESS_PREFIX, abort_reader, fetch_metadata, parse_progress_percent,
    spawn_reader, spawn_yt_dlp, stderr_snippet, stop_yt_dlp,
};
use super::{
    AUDIO_EXT, AppState, REDIS_KEY_TRACKS, REDIS_KEY_TRACKS_ORDER, is_upload_id, now_f64, watch_url,
};
use redis::AsyncCommands;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Holds one directory per download attempt.
const DOWNLOAD_STAGING_DIR: &str = ".downloads";
const STAGING_DIR_ATTEMPTS: u32 = 16;
static DOWNLOAD_ATTEMPT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Coordinates the yt-dlp work on one video with a deletion of its track. Held
/// in `AppState::extract_slots` while in use.
#[derive(Default)]
pub(crate) struct ExtractSlot {
    /// The second of two callers finds the finished track in the cache.
    lock: Mutex<()>,
    /// Set by a deletion of this video's track, which does not wait for a
    /// running fetch: the writer sees it at its commit point and undoes its own
    /// registration.
    deleted: AtomicBool,
}

impl ExtractSlot {
    pub(crate) fn mark_deleted(&self) {
        self.deleted.store(true, Ordering::SeqCst);
    }

    fn is_deleted(&self) -> bool {
        self.deleted.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMode {
    Download,
    /// Register metadata only (see [`AudioTrack::streamed`]).
    Stream,
}

impl FetchMode {
    pub fn new(stream: bool) -> Self {
        if stream { Self::Stream } else { Self::Download }
    }
}

impl AppState {
    pub async fn extract_audio(
        self: &Arc<Self>,
        video_id: &str,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let work = self.under_extract_slot(video_id, cancel, async |slot| {
            self.extract_audio_locked(video_id, mode, slot, cancel)
                .await
        });
        self.with_progress(video_id, video_id, work).await
    }

    /// Run `work` holding the video's extract slot. Reported as a cancellation
    /// while a deletion is in flight.
    pub(super) async fn under_extract_slot<F>(
        self: &Arc<Self>,
        video_id: &str,
        cancel: &CancellationToken,
        work: F,
    ) -> Result<AudioTrack, DownloadError>
    where
        // Lent, so `work` cannot outlive the guard.
        F: AsyncFnOnce(&ExtractSlot) -> Result<AudioTrack, DownloadError>,
    {
        let slot = self.extract_slot(video_id).await;
        let guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            guard = slot.lock.lock() => Some(guard),
        };
        let result = match guard {
            Some(guard) if !cancel.is_cancelled() && !slot.is_deleted() => {
                let result = work(&slot).await;
                drop(guard);
                result
            }
            _ => Err(DownloadError::Cancelled),
        };
        self.release_extract_slot(video_id, &slot).await;

        result
    }

    /// Always paired with `release_extract_slot`.
    pub(crate) async fn extract_slot(&self, video_id: &str) -> Arc<ExtractSlot> {
        let mut slots = self.extract_slots.lock().await;
        slots.entry(video_id.to_string()).or_default().clone()
    }

    /// Drop the slot once this caller is its last user: the map and the caller
    /// hold one reference each.
    pub(crate) async fn release_extract_slot(&self, video_id: &str, slot: &Arc<ExtractSlot>) {
        let mut slots = self.extract_slots.lock().await;
        if slots
            .get(video_id)
            .is_some_and(|current| Arc::ptr_eq(current, slot) && Arc::strong_count(slot) <= 2)
        {
            slots.remove(video_id);
        }
    }

    async fn extract_audio_locked(
        self: &Arc<Self>,
        video_id: &str,
        mode: FetchMode,
        slot: &ExtractSlot,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        // Old formats (mp3 etc.) do not match AUDIO_MIME, so they are fetched
        // again.
        if let Some(track) = self.get_track(video_id).await {
            DownloadError::check(cancel)?;
            if track.is_live {
                tracing::info!("Cache hit (live): {}", video_id);
                return Ok(track);
            }
            // Asked for as a download, a streamed track is fetched.
            if track.streamed && mode == FetchMode::Stream {
                tracing::info!("Cache hit (streamed): {}", video_id);
                return Ok(track);
            }
            let path = Path::new(&track.file_path);
            if path.extension().is_some_and(|ext| ext == AUDIO_EXT) && path.exists() {
                tracing::info!("Cache hit: {}", video_id);
                return Ok(track);
            }
        }

        self.fetch_and_register(video_id, mode, slot, cancel).await
    }

    async fn fetch_and_register(
        &self,
        video_id: &str,
        mode: FetchMode,
        slot: &ExtractSlot,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let url = fetchable_url(video_id)?;
        tracing::info!("Fetching metadata: {}", video_id);
        let meta = fetch_metadata(&url, Some(cancel)).await?;
        let title = AudioTrack::extract_title(video_id, &meta);
        let is_live = AudioTrack::extract_is_live(&meta);
        let streamed = !is_live && mode == FetchMode::Stream;
        self.set_download_meta(video_id, &title, is_live || streamed)
            .await;
        DownloadError::check(cancel)?;

        // Live streams cannot be saved, and a streamed track's CDN URL expires
        // within hours: both are resolved at playback time.
        let mut published_path = None;
        let track = if is_live || streamed {
            if is_live {
                tracing::info!("Live stream detected, skipping download: {}", video_id);
            } else {
                tracing::info!("Registering for streaming, skipping download: {}", video_id);
            }
            AudioTrack {
                streamed,
                ..AudioTrack::from_meta(video_id, &meta, now_f64(), String::new())
            }
        } else {
            let output_path = self.cache_dir.join(format!("{video_id}.{AUDIO_EXT}"));
            let output_str = output_path.to_string_lossy().to_string();
            let staging_dir = self.create_staging_dir(video_id).await?;
            let staged_path = staging_dir.join(format!("{video_id}.{AUDIO_EXT}"));

            tracing::info!("Downloading: {}", title);
            // `?` here would leak the staging directory.
            let published = async {
                self.run_download(video_id, &url, &staged_path, cancel)
                    .await?;
                rebuild_container(&staged_path, AudioTrack::extract_duration(&meta), cancel).await;
                self.publish_download(cancel, &staged_path, &output_path)
                    .await
            }
            .await;
            remove_staging_dir(&staging_dir).await;
            published?;
            published_path = Some(output_path);

            AudioTrack::from_meta(video_id, &meta, now_f64(), output_str)
        };

        if published_path.is_none() {
            // The commit point. The guard is dropped before the Redis call, so
            // a stalled Redis cannot delay a Stop all.
            let _commit_guard = self.download_cancel.lock().await;
            DownloadError::check(cancel)?;
        }
        self.register_track(&track, published_path.as_deref(), slot)
            .await?;
        tracing::info!("Ready: {} ({}s)", track.title, track.duration);
        Ok(track)
    }

    /// Store a new track at the front of the library.
    pub(super) async fn register_track(
        &self,
        track: &AudioTrack,
        published_path: Option<&Path>,
        slot: &ExtractSlot,
    ) -> Result<(), DownloadError> {
        let video_id = &track.id;
        // Registration makes the track visible, so a failure here has to
        // surface rather than report a phantom success.
        let json_str = match track.to_redis_json() {
            Ok(json) => json,
            Err(e) => {
                if let Some(path) = published_path {
                    let _ = tokio::fs::remove_file(path).await;
                }
                return Err(DownloadError::Failed(format!(
                    "Failed to serialize track: {e}"
                )));
            }
        };
        // The track is committed from here. Redis may have applied HSET even if
        // the response was lost, so a published file is left in place: a
        // registered track must never point at a missing cache, and the cache
        // scanner can recover it if the HSET truly failed.
        let mut conn = self.redis.clone();
        conn.hset::<_, _, _, ()>(REDIS_KEY_TRACKS, video_id, json_str)
            .await
            .map_err(|e| DownloadError::Failed(format!("Failed to register track: {e}")))?;
        // LREM first, as a re-fetched track is already listed. Order is
        // cosmetic, so failures are only logged.
        {
            let _guard = self.order_lock.lock().await;
            warn_redis!(
                "removing {video_id} from track order",
                conn.lrem(REDIS_KEY_TRACKS_ORDER, 0, video_id).await
            );
            warn_redis!(
                "prepending {video_id} to track order",
                conn.lpush(REDIS_KEY_TRACKS_ORDER, video_id).await
            );
        }

        // A deletion that started mid-download has already run, so the writes
        // above are undone here.
        if slot.is_deleted() {
            self.discard_registration(video_id, published_path).await;
            return Err(DownloadError::Cancelled);
        }
        Ok(())
    }

    async fn discard_registration(&self, video_id: &str, published_path: Option<&Path>) {
        self.delete_track_registration(video_id, published_path)
            .await;
        let mut conn = self.redis.clone();
        let _guard = self.order_lock.lock().await;
        warn_redis!(
            "removing {video_id} from track order",
            conn.lrem(REDIS_KEY_TRACKS_ORDER, 0, video_id).await
        );
        tracing::info!("Discarded {video_id}: deleted while its registration was in flight");
    }

    /// Re-fetch metadata for library tracks in the background.
    ///
    /// As in every `start_*` job, the token is taken before spawning, so a stop
    /// arriving right after the call still applies.
    pub async fn start_metadata_refresh(self: &Arc<Self>, video_ids: Vec<String>) {
        let cancel = self.download_token().await;
        let state = self.clone();
        tokio::spawn(async move {
            let job = VideoJob::new("Metadata refresh", "refreshed", "deleted while fetching");
            let (state, cancel) = (&state, &cancel);
            job.run(&video_ids, cancel, |video_id| async move {
                let track = state.refresh_video_metadata(&video_id, cancel).await?;
                state.broadcast_tracks();
                tracing::info!("Metadata refreshed: {} ({video_id})", track.title);
                Ok(Visited::Done)
            })
            .await;
        });
    }

    /// Download videos the library has a place for but no file for, in the
    /// background.
    pub async fn start_track_recovery(
        self: &Arc<Self>,
        video_ids: Vec<String>,
        streamed: std::collections::HashSet<String>,
    ) {
        let cancel = self.download_token().await;
        let state = self.clone();
        tokio::spawn(async move {
            // As stored: import placeholders are what is being recovered.
            let snapshot = state.track_order().await;
            let job = VideoJob::new("Track recovery", "recovered", "deleted while downloading");
            let (state, cancel, snapshot, streamed) = (&state, &cancel, &snapshot, &streamed);
            job.run(&video_ids, cancel, |video_id| async move {
                let mode = FetchMode::new(streamed.contains(&video_id));
                let track = state
                    .fetch_in_place(&video_id, mode, snapshot, cancel)
                    .await?;
                tracing::info!("Recovered: {} ({video_id})", track.title);
                Ok(Visited::Done)
            })
            .await;
        });
    }

    /// Fetch a video and put it back where `snapshot` had it in the order.
    async fn fetch_in_place(
        self: &Arc<Self>,
        video_id: &str,
        mode: FetchMode,
        snapshot: &[String],
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let track = self.extract_audio(video_id, mode, cancel).await?;
        self.restore_order_position(video_id, snapshot).await;
        self.broadcast_tracks();
        Ok(track)
    }

    /// Download streamed tracks in the background, each keeping its place.
    pub async fn start_track_download(self: &Arc<Self>, video_ids: Vec<String>) {
        let cancel = self.download_token().await;
        let state = self.clone();
        tokio::spawn(async move {
            let snapshot = state.track_order().await;
            let job = VideoJob::new("Track download", "downloaded", "deleted while downloading");
            let (state, cancel, snapshot) = (&state, &cancel, &snapshot);
            job.run(&video_ids, cancel, |video_id| async move {
                if !state.get_track(&video_id).await.is_some_and(|t| t.streamed) {
                    return Ok(Visited::Skipped);
                }
                let track = state
                    .fetch_in_place(&video_id, FetchMode::Download, snapshot, cancel)
                    .await?;
                state
                    .refresh_current_tracks(std::slice::from_ref(&track))
                    .await;
                state.broadcast_devices().await;
                tracing::info!("Downloaded: {} ({video_id})", track.title);
                Ok(Visited::Done)
            })
            .await;
        });
    }

    /// Turn cached tracks into streamed ones, deleting their files, and return
    /// how many changed. A track being worked on is skipped.
    pub async fn release_downloads(&self, video_ids: &[String]) -> Vec<AudioTrack> {
        let mut released = Vec::new();
        for video_id in video_ids {
            let slot = self.extract_slot(video_id).await;
            let track = match slot.lock.try_lock() {
                Ok(_guard) if !slot.is_deleted() => {
                    self.release_download_locked(video_id, &slot).await
                }
                _ => None,
            };
            self.release_extract_slot(video_id, &slot).await;
            released.extend(track);
        }
        self.refresh_current_tracks(&released).await;
        released
    }

    async fn release_download_locked(
        &self,
        video_id: &str,
        slot: &ExtractSlot,
    ) -> Option<AudioTrack> {
        let existing = self
            .get_track(video_id)
            .await
            .filter(AudioTrack::can_release)?;
        let track = AudioTrack {
            streamed: true,
            file_path: String::new(),
            ..existing.clone()
        };
        // A failure in between leaves an unclaimed file rather than a track
        // without its file.
        self.rewrite_track_entry(&track, slot)
            .await
            .inspect_err(|e| tracing::warn!("Releasing track {video_id}: {e}"))
            .ok()?;
        if !existing.file_path.is_empty()
            && let Err(e) = tokio::fs::remove_file(&existing.file_path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Failed to remove {}: {e}", existing.file_path);
        }
        tracing::info!("Released to streaming: {} ({video_id})", track.title);
        Some(track)
    }

    /// Write `track` over its stored entry, undoing it if a deletion ran since
    /// the entry was read. The file is the deletion's to remove.
    async fn rewrite_track_entry(
        &self,
        track: &AudioTrack,
        slot: &ExtractSlot,
    ) -> Result<(), DownloadError> {
        let json_str = track
            .to_redis_json()
            .map_err(|e| DownloadError::Failed(format!("Failed to serialize track: {e}")))?;
        let mut conn = self.redis.clone();
        conn.hset::<_, _, _, ()>(REDIS_KEY_TRACKS, &track.id, json_str)
            .await
            .map_err(|e| DownloadError::Failed(format!("Failed to update track: {e}")))?;
        if slot.is_deleted() {
            self.discard_registration(&track.id, None).await;
            return Err(DownloadError::Cancelled);
        }
        Ok(())
    }

    async fn refresh_video_metadata(
        self: &Arc<Self>,
        video_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        self.under_extract_slot(video_id, cancel, async |slot| {
            self.refresh_metadata_locked(video_id, slot, cancel).await
        })
        .await
    }

    async fn refresh_metadata_locked(
        self: &Arc<Self>,
        video_id: &str,
        slot: &ExtractSlot,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let Some(existing) = self.get_track(video_id).await else {
            return Err("Track not found".into());
        };

        let work = self.fetch_and_rewrite_metadata(&existing, slot, cancel);
        self.with_progress(video_id, &existing.title, work).await
    }

    async fn fetch_and_rewrite_metadata(
        &self,
        existing: &AudioTrack,
        slot: &ExtractSlot,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let video_id = &existing.id;
        tracing::info!("Refreshing metadata: {video_id}");
        let meta = fetch_metadata(&fetchable_url(video_id)?, Some(cancel)).await?;

        // An ended stream reports itself as a normal video, so what describes
        // the local copy is carried over.
        let track = AudioTrack {
            is_live: existing.is_live,
            streamed: existing.streamed,
            ..AudioTrack::from_meta(
                video_id,
                &meta,
                existing.created_at,
                existing.file_path.clone(),
            )
        };

        DownloadError::check(cancel)?;
        self.rewrite_track_entry(&track, slot).await?;
        Ok(track)
    }

    /// The retry covers a leftover directory from a crashed run.
    pub(super) async fn create_staging_dir(&self, video_id: &str) -> Result<PathBuf, String> {
        let root = self.cache_dir.join(DOWNLOAD_STAGING_DIR);
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| format!("Failed to create download staging directory: {e}"))?;

        for _ in 0..STAGING_DIR_ATTEMPTS {
            let seq = DOWNLOAD_ATTEMPT_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("{video_id}-{}-{seq:x}", std::process::id()));
            match tokio::fs::create_dir(&path).await {
                Ok(()) => return Ok(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed to create download staging directory: {e}")),
            }
        }
        Err("Failed to allocate a download staging directory".to_string())
    }

    /// Move a finished download into the cache under the cancellation lock:
    /// either a stop wins and no file appears, or the file stays.
    pub(super) async fn publish_download(
        &self,
        cancel: &CancellationToken,
        staged_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        let _commit_guard = self.download_cancel.lock().await;
        DownloadError::check(cancel)?;
        Ok(link_into_cache(staged_path, output_path).await?)
    }

    /// Intermediates land beside `staged_path`.
    async fn run_download(
        &self,
        video_id: &str,
        url: &str,
        staged_path: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), DownloadError> {
        DownloadError::check(cancel)?;
        let staged_str = staged_path.to_string_lossy().to_string();
        // AAC needs only a remux. Some sites offer only muxed video, whose
        // audio -x extracts.
        let format_spec = format!("bestaudio[ext={AUDIO_EXT}]/bestaudio/best");
        let progress_template = format!("download:{PROGRESS_PREFIX}%(progress._percent_str)s");
        let mut child = spawn_yt_dlp([
            "-f",
            &format_spec,
            "-x",
            "--audio-format",
            AUDIO_EXT,
            "-o",
            &staged_str,
            "--no-playlist",
            "--newline",
            "--progress-template",
            &progress_template,
            url,
        ])
        .map_err(|e| format!("Download error: {e}"))?;

        // Drained on its own task, so a full pipe cannot block yt-dlp.
        let stderr_task = child.stderr.take().map(spawn_reader);

        // lines() errors on non-UTF-8, which would close the pipe and kill
        // yt-dlp.
        if let Some(stdout) = child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let read = tokio::select! {
                    read = reader.read_until(b'\n', &mut buf) => read,
                    _ = cancel.cancelled() => {
                        stop_yt_dlp(&mut child).await;
                        abort_reader(stderr_task);
                        return Err(DownloadError::Cancelled);
                    }
                };
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        if let Some(percent) = parse_progress_percent(line.trim_end()) {
                            self.set_download_percent(video_id, percent).await;
                        }
                    }
                }
            }
        }

        let status = tokio::select! {
            result = child.wait() => result.map_err(|e| format!("Download error: {e}"))?,
            _ = cancel.cancelled() => {
                stop_yt_dlp(&mut child).await;
                abort_reader(stderr_task);
                return Err(DownloadError::Cancelled);
            }
        };
        if !status.success() {
            return Err(DownloadError::Failed(format!(
                "Failed to download audio: {}",
                stderr_snippet(stderr_task).await
            )));
        }
        Ok(())
    }

    /// Only safe at startup, when no download owns a directory yet.
    pub async fn clear_download_staging(&self) {
        remove_staging_dir(&self.cache_dir.join(DOWNLOAD_STAGING_DIR)).await;
    }
}

fn fetchable_url(track_id: &str) -> Result<String, DownloadError> {
    watch_url(track_id).ok_or_else(|| {
        if is_upload_id(track_id) {
            "An uploaded file cannot be fetched again; upload it once more".into()
        } else {
            "Unsupported track ID".into()
        }
    })
}

async fn remove_staging_dir(path: &Path) {
    if let Err(e) = tokio::fs::remove_dir_all(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            "Failed to remove download staging directory {}: {e}",
            path.display()
        );
    }
}

/// Publish a staged file into the cache. Hard linking is atomic and fails
/// rather than clobbering an existing cache entry, so a download that finishes
/// alongside an already-cached copy can never truncate what is being served.
async fn link_into_cache(staged_path: &Path, output_path: &Path) -> Result<(), String> {
    tokio::fs::hard_link(staged_path, output_path)
        .await
        .map_err(|e| format!("Failed to publish downloaded audio: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staging_test_dir(label: &str) -> PathBuf {
        let seq = DOWNLOAD_ATTEMPT_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "echo-multiroom-{label}-{}-{seq}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn publishing_download_never_overwrites_existing_cache() {
        let root = staging_test_dir("publish");
        let attempt = root.join("attempt");
        tokio::fs::create_dir_all(&attempt).await.unwrap();
        let staged = attempt.join("track.m4a");
        let output = root.join("track.m4a");
        tokio::fs::write(&staged, b"new").await.unwrap();
        tokio::fs::write(&output, b"existing").await.unwrap();

        assert!(link_into_cache(&staged, &output).await.is_err());
        assert_eq!(tokio::fs::read(&output).await.unwrap(), b"existing");

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn staging_cleanup_only_removes_the_target_attempt() {
        let root = staging_test_dir("cleanup");
        let attempt = root.join("attempt-a");
        let other = root.join("attempt-b");
        tokio::fs::create_dir_all(&attempt).await.unwrap();
        tokio::fs::create_dir_all(&other).await.unwrap();
        tokio::fs::write(attempt.join("track.m4a.part"), b"partial")
            .await
            .unwrap();
        tokio::fs::write(other.join("keep.m4a.part"), b"other")
            .await
            .unwrap();

        remove_staging_dir(&attempt).await;

        assert!(!attempt.exists());
        assert_eq!(
            tokio::fs::read(other.join("keep.m4a.part")).await.unwrap(),
            b"other"
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
