//! Shared application state. Each module contributes its own `impl AppState`:
//!
//! - [`model`] — wire types, and the tokens identifying a queued play
//! - [`track`] — the audio library: registration, ordering, selection
//! - [`matching`] — ranking stored text against a spoken phrase
//! - [`migrate`] — moving keys stored under the project's former name
//! - [`device`] — per-device state, pending commands, Up Next queues
//! - [`playback`] — playback mode and the sleep timer
//! - [`playlist`] — named playlists and YouTube playlist import
//! - [`cache`] — reconciling the cache directory with the library
//! - [`library`] — exporting the library structure and importing it back
//! - [`download`] — downloading audio and refreshing track metadata
//! - [`progress`] — what clients are told about that work while it runs
//! - [`relay`] — where a streamed track's audio comes from at playback time
//! - [`remux`] — rebuilding a downloaded file's container before it is served
//! - [`job`] — the stopping rules shared by the background per-video jobs
//! - [`ytdlp`] — running yt-dlp and reaping its process group
//! - [`upload`] — registering an uploaded audio file
//! - [`url`] — recognizing supported URLs, and the track IDs they map to

use download::ExtractSlot;
use model::{DownloadProgress, FailureRecord};
use redis::aio::ConnectionManager;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, broadcast};
use tokio::time;
use tokio_util::sync::CancellationToken;

mod cache;
mod device;
mod download;
mod job;
mod library;
mod matching;
mod migrate;
mod model;
mod playback;
mod playlist;
mod progress;
mod relay;
mod remux;
mod track;
mod upload;
mod url;
mod ytdlp;

pub use download::FetchMode;
pub use library::LIBRARY_EXPORT_VERSION;
pub(crate) use model::PlaylistJson;
pub use model::{
    AudioTrack, CacheReport, DeviceState, DeviceUpdate, LibraryExport, PendingCommand,
    PlayAllRequest, PlayRequest, PlaylistNameError, ReorderOutcome, ReorderRequest, SeekRequest,
    SyncRequest, WriteOutcome, auto_token, is_auto_token, new_token, token_start_offset,
    token_track_id, with_start_offset,
};
pub use relay::{RelaySource, live_source};
pub use upload::{StagedUpload, UploadInfo};
pub(crate) use url::watch_url;
pub use url::{UrlKind, classify_url, is_upload_id};
pub use ytdlp::{DownloadError, run_yt_dlp};
pub(crate) use ytdlp::{spawn_reader, stderr_snippet};

/// Shared by every key below; renaming one needs a migration (see [`migrate`]).
const REDIS_KEY_PREFIX: &str = "multiroom:";
pub(crate) const REDIS_KEY_ACTIVE_PLAYLIST: &str = "multiroom:active_playlist";
pub(crate) const REDIS_KEY_DEVICES: &str = "multiroom:devices";
pub(crate) const REDIS_KEY_PLAYBACK_MODE: &str = "multiroom:playback_mode";
pub(crate) const REDIS_KEY_PLAYLISTS: &str = "multiroom:playlists";
pub(crate) const REDIS_KEY_PLAYLISTS_ORDER: &str = "multiroom:playlists_order";
pub(crate) const REDIS_KEY_SLEEP_TIMER: &str = "multiroom:sleep_timer";
const REDIS_KEY_STREAM_SECRET: &str = "multiroom:stream_secret";
pub(crate) const REDIS_KEY_TRACKS: &str = "multiroom:tracks";
pub(crate) const REDIS_KEY_TRACKS_ORDER: &str = "multiroom:tracks_order";
pub(crate) const REDIS_PENDING_PREFIX: &str = "multiroom:pending";
const REDIS_PLAYLIST_PREFIX: &str = "multiroom:playlist";
const REDIS_PLAYLIST_SEEN_PREFIX: &str = "multiroom:playlist_seen";
/// Each entry is a unique "{track_id}#{millis}" string used as the AudioPlayer
/// token, so playback events can match and consume entries by value.
const REDIS_QUEUE_PREFIX: &str = "multiroom:queue";

/// Must be kept in sync with AUDIO_MIME.
pub(crate) const AUDIO_EXT: &str = "m4a";
pub const AUDIO_MIME: &str = "audio/mp4";

fn audio_file_name(track_id: &str) -> String {
    format!("{track_id}.{AUDIO_EXT}")
}

/// Log a failed Redis command. A macro, as `fmt::Arguments` held across the
/// await would not be `Send`.
macro_rules! warn_redis {
    ($what:literal, $result:expr) => {{
        let result: redis::RedisResult<()> = $result;
        if let Err(e) = result {
            tracing::warn!("Redis error {}: {e}", format_args!($what));
        }
    }};
}
pub(crate) use warn_redis;

/// The value Redis returned, or `$fallback` with the error logged. Only where
/// the fallback is merely worse, not wrong.
macro_rules! redis_or {
    ($what:literal, $result:expr, $fallback:expr) => {
        match $result {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!("Redis error {}: {e}", format_args!($what));
                $fallback
            }
        }
    };
}
pub(crate) use redis_or;

pub(crate) fn pending_key(device_id: &str) -> String {
    format!("{REDIS_PENDING_PREFIX}:{device_id}")
}

pub(crate) fn queue_key(device_id: &str) -> String {
    format!("{REDIS_QUEUE_PREFIX}:{device_id}")
}

pub(crate) fn playlist_key(playlist_id: &str) -> String {
    format!("{REDIS_PLAYLIST_PREFIX}:{playlist_id}")
}

/// The generated signing key, shared through Redis so signed URLs survive a
/// restart. A Redis failure degrades to a process-private key.
async fn shared_stream_secret(conn: &mut ConnectionManager, fresh: String) -> String {
    use redis::AsyncCommands;

    match conn
        .set_nx::<_, _, bool>(REDIS_KEY_STREAM_SECRET, &fresh)
        .await
    {
        Ok(true) => fresh,
        Ok(false) => redis_or!(
            "reading the stream URL signing key",
            conn.get::<_, Option<String>>(REDIS_KEY_STREAM_SECRET).await,
            None
        )
        .filter(|stored| !stored.is_empty())
        .unwrap_or(fresh),
        Err(e) => {
            tracing::warn!(
                "Redis error storing the stream URL signing key: {e}; \
                 signed stream URLs will not survive a restart"
            );
            fresh
        }
    }
}

pub struct AppState {
    redis: ConnectionManager,
    pub tx: broadcast::Sender<String>,
    pub cache_dir: PathBuf,
    pub api_token: Option<String>,
    /// API_TOKEN when set, otherwise a key shared through Redis.
    pub stream_secret: String,
    restoring: AtomicBool,
    /// Serializes changes to the order lists, so a reorder's read-then-replace
    /// does not interleave with other writes.
    order_lock: Mutex<()>,
    /// Serializes playlist name checks with their writes.
    playlist_name_lock: Mutex<()>,
    /// Playlists an import or sync worker is currently filling.
    importing: std::sync::Mutex<HashSet<String>>,
    /// See [`ExtractSlot`].
    extract_slots: Mutex<HashMap<String, Arc<ExtractSlot>>>,
    downloads: Mutex<HashMap<String, DownloadProgress>>,
    /// Cancelling swaps this token, so work started afterwards is unaffected.
    download_cancel: Mutex<CancellationToken>,
    /// By device, then track: failures of the current and the enqueued track
    /// must not reset each other's count.
    playback_failures: Mutex<HashMap<String, HashMap<String, FailureRecord>>>,
    /// See [`relay`].
    relay_sources: Mutex<HashMap<String, relay::SourceSlot>>,
    /// Tells a spawned timer task that it has been superseded.
    sleep_timer_gen: AtomicU64,
    /// Bumped on every track-list change, so a client can tell whether a page
    /// it fetched is current.
    tracks_rev: AtomicU64,
}

impl AppState {
    pub async fn new(
        api_token: Option<String>,
        redis_url: &str,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let (tx, _) = broadcast::channel::<String>(256);
        // Not fatal: a missing cache directory explains later errors.
        let cache_dir = std::env::current_dir()
            .inspect_err(|e| tracing::warn!("Cannot read the working directory: {e}"))
            .unwrap_or_default()
            .join("audio_cache");
        if let Err(e) = std::fs::create_dir_all(&cache_dir) {
            tracing::warn!(
                "Failed to create the audio cache directory {}: {e}",
                cache_dir.display()
            );
        }

        let client = redis::Client::open(redis_url)?;
        // The URL may carry a password, so it goes out redacted.
        let mut redis = time::timeout(time::Duration::from_secs(5), ConnectionManager::new(client))
            .await
            .map_err(|_| {
                format!(
                    "Redis connection timed out ({})",
                    crate::redact_url(redis_url)
                )
            })??;

        migrate::migrate_legacy_keys(&mut redis)
            .await
            .map_err(|e| format!("Failed to migrate Redis keys: {e}"))?;

        let stream_secret = match &api_token {
            Some(token) => token.clone(),
            None => {
                let fresh = crate::auth::random_secret()
                    .ok_or("Failed to generate a stream URL signing key")?;
                shared_stream_secret(&mut redis, fresh).await
            }
        };

        Ok(Arc::new(Self {
            redis,
            tx,
            cache_dir,
            api_token,
            stream_secret,
            restoring: AtomicBool::new(false),
            order_lock: Mutex::new(()),
            playlist_name_lock: Mutex::new(()),
            importing: Default::default(),
            extract_slots: Mutex::new(HashMap::new()),
            downloads: Mutex::new(HashMap::new()),
            download_cancel: Mutex::new(CancellationToken::new()),
            playback_failures: Mutex::new(HashMap::new()),
            relay_sources: Mutex::new(HashMap::new()),
            sleep_timer_gen: AtomicU64::new(0),
            tracks_rev: AtomicU64::new(0),
        }))
    }

    pub(crate) fn broadcast(&self, msg: Value) {
        let _ = self.tx.send(msg.to_string());
    }

    /// Lets the async `broadcast_*` skip their Redis reads.
    fn has_clients(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    pub async fn broadcast_devices(&self) {
        if !self.has_clients() {
            return;
        }
        self.broadcast(json!({
            "type": "device_update",
            "devices": self.devices_json().await,
        }));
    }

    pub fn broadcast_tracks(&self) {
        // Bumped first, so the revision is never older than this frame.
        self.tracks_rev.fetch_add(1, Ordering::SeqCst);
        self.broadcast(tracks_update_message());
    }

    /// Sample it *before* reading the list, so a change landing mid-read shows
    /// up as a newer revision.
    pub fn tracks_rev(&self) -> u64 {
        self.tracks_rev.load(Ordering::SeqCst)
    }

    pub async fn broadcast_playlists(&self) {
        if !self.has_clients() {
            return;
        }
        self.broadcast(json!({
            "type": "playlists_update",
            "playlists": self.playlists_json().await,
        }));
    }

    pub async fn broadcast_active_playlist(&self) {
        if !self.has_clients() {
            return;
        }
        self.broadcast(json!({
            "type": "active_playlist_update",
            "playlist": self.active_playlist().await,
        }));
    }

    pub async fn broadcast_playlist_membership(&self) {
        self.broadcast_playlists().await;
        self.broadcast_tracks();
    }

    pub async fn broadcast_track_removal(&self) {
        self.broadcast_tracks();
        self.broadcast_devices().await;
        self.broadcast_playlists().await;
    }
}

pub fn tracks_update_message() -> Value {
    json!({ "type": "tracks_update" })
}

/// A clock predating 1970 reads as zero.
pub(crate) fn since_epoch() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn time_id() -> String {
    let d = since_epoch();
    format!("{:x}{:05x}", d.as_millis(), d.subsec_nanos() & 0xfffff)
}

pub(crate) fn now_f64() -> f64 {
    since_epoch().as_secs_f64()
}

#[cfg(test)]
pub(crate) fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}
