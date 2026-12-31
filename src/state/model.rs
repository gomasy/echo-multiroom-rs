//! Data types stored in Redis and sent to clients, and the AudioPlayer tokens.
//! No Redis access lives here.

use super::{is_upload_id, now_f64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Failures closer than this are counted as consecutive.
const FAILURE_RESET_SECS: f64 = 60.0;

/// "{track_id}#{millis}", an AudioPlayer token and queue entry. Unique per
/// play, as Alexa ignores an ENQUEUE repeating the current token.
pub fn new_token(track_id: &str) -> String {
    let millis = (now_f64() * 1000.0) as u64;
    format!("{track_id}#{millis}")
}

/// Track IDs never contain '#'.
pub fn token_track_id(token: &str) -> &str {
    token.split('#').next().unwrap_or(token)
}

const AUTO_TOKEN_SUFFIX: &str = "#auto";

/// Marks auto-continued playback. An ENQUEUE cannot be revoked, so
/// PlaybackStarted stops marked plays if the mode is "off" by then.
pub fn auto_token(track_id: &str) -> String {
    format!("{}{AUTO_TOKEN_SUFFIX}", new_token(track_id))
}

pub fn is_auto_token(token: &str) -> bool {
    token.ends_with(AUTO_TOKEN_SUFFIX)
}

const START_SEGMENT_PREFIX: &str = "from";

/// Append `#from<start_ms>` (ahead of the auto suffix). An Echo reports
/// positions relative to where the relay started, and the token is what each
/// event carries back.
pub fn with_start_offset(token: &str, start_ms: u64) -> String {
    if start_ms == 0 {
        return token.to_string();
    }
    let (head, auto) = match token.strip_suffix(AUTO_TOKEN_SUFFIX) {
        Some(head) => (head, AUTO_TOKEN_SUFFIX),
        None => (token, ""),
    };
    format!("{head}#{START_SEGMENT_PREFIX}{start_ms}{auto}")
}

/// The start recorded by [`with_start_offset`], else zero.
pub fn token_start_offset(token: &str) -> u64 {
    token
        .split('#')
        .skip(1)
        .find_map(|segment| segment.strip_prefix(START_SEGMENT_PREFIX)?.parse().ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioTrack {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub thumbnail: String,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub channel: String,
    /// On air or upcoming; both play via the live relay.
    #[serde(default)]
    pub is_live: bool,
    /// Relayed from the CDN. Never set together with `is_live`.
    #[serde(default)]
    pub streamed: bool,
    /// Scheduled start (Unix secs) while the stream is upcoming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_start: Option<f64>,
    #[serde(default)]
    pub created_at: f64,
    /// Only written by to_redis_json.
    #[serde(skip)]
    pub file_path: String,
}

impl AudioTrack {
    pub(crate) fn to_redis_json(&self) -> serde_json::Result<String> {
        let mut v = serde_json::to_value(self)?;
        v["file_path"] = json!(self.file_path);
        Ok(v.to_string())
    }

    /// A second short of the end. `None` when the length is unknown.
    pub fn max_offset_ms(&self) -> Option<u64> {
        (self.duration > 0).then(|| self.duration.saturating_mul(1000).saturating_sub(1000))
    }

    pub fn clamp_offset_ms(&self, offset_ms: u64) -> u64 {
        self.max_offset_ms()
            .map_or(offset_ms, |max| offset_ms.min(max))
    }

    pub fn keeps_file(&self) -> bool {
        !self.is_live && !self.streamed
    }

    pub fn is_upload(&self) -> bool {
        is_upload_id(&self.id)
    }

    pub fn can_release(&self) -> bool {
        self.keeps_file() && !self.is_upload()
    }

    pub(crate) fn extract_title(id: &str, meta: &Value) -> String {
        meta["title"].as_str().unwrap_or(id).to_string()
    }

    pub(crate) fn extract_channel(meta: &Value) -> String {
        meta["channel"]
            .as_str()
            .or_else(|| meta["uploader"].as_str())
            .unwrap_or("")
            .to_string()
    }

    /// Some sites report plain HTTP, which a page served over HTTPS may not load.
    fn extract_thumbnail(meta: &Value) -> String {
        let url = meta["thumbnail"].as_str().unwrap_or("");
        match url.strip_prefix("http://") {
            Some(rest) => format!("https://{rest}"),
            None => url.to_string(),
        }
    }

    /// Flat playlist entries carry a float. Anything unusable reads as zero.
    pub(crate) fn extract_duration(meta: &Value) -> u64 {
        let duration = &meta["duration"];
        duration
            .as_u64()
            .or_else(|| {
                let secs = duration.as_f64()?;
                (secs.is_finite() && secs >= 0.0).then_some(secs as u64)
            })
            .unwrap_or(0)
    }

    pub(crate) fn extract_is_live(meta: &Value) -> bool {
        matches!(
            meta["live_status"].as_str(),
            Some("is_live" | "is_upcoming")
        )
    }

    /// Finished videos carry `release_timestamp` too.
    pub(crate) fn extract_scheduled_start(meta: &Value) -> Option<f64> {
        (meta["live_status"] == "is_upcoming")
            .then(|| meta["release_timestamp"].as_f64())
            .flatten()
            .filter(|t| *t > 0.0)
    }

    pub(crate) fn is_upcoming(&self, now: f64) -> bool {
        self.scheduled_start.is_some_and(|start| start > now)
    }

    pub(crate) fn from_meta(id: &str, meta: &Value, created_at: f64, file_path: String) -> Self {
        Self {
            id: id.to_string(),
            title: Self::extract_title(id, meta),
            thumbnail: Self::extract_thumbnail(meta),
            duration: Self::extract_duration(meta),
            channel: Self::extract_channel(meta),
            is_live: Self::extract_is_live(meta),
            streamed: false,
            scheduled_start: Self::extract_scheduled_start(meta),
            created_at,
            file_path,
        }
    }

    pub(crate) fn from_redis_json(s: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(s).ok()?;
        let file_path = v["file_path"].as_str()?.to_string();
        let mut track: Self = serde_json::from_value(v).ok()?;
        track.file_path = file_path;
        Some(track)
    }

    #[cfg(test)]
    pub(crate) fn stub(id: &str) -> Self {
        Self::from_meta(id, &Value::Null, 0.0, String::new())
    }
}

#[derive(Serialize)]
pub struct TrackJson {
    #[serde(flatten)]
    pub track: AudioTrack,
    /// Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub file_missing: bool,
}

/// Track IDs are stored in a separate list (multiroom:playlist:{id}).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub created_at: f64,
    /// The YouTube playlist ID it was imported from, which a sync reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct PlaylistJson {
    #[serde(flatten)]
    pub(crate) playlist: Playlist,
    pub(crate) count: usize,
}

/// A sync that found nothing new reports zero.
pub struct PlaylistImportInfo {
    pub name: String,
    pub total: usize,
}

/// See [`super::cache`].
#[derive(Serialize)]
pub struct CacheReport {
    /// Orphans included.
    pub total_bytes: u64,
    pub file_count: usize,
    /// Largest first.
    pub orphans: Vec<OrphanFile>,
    /// In library order.
    pub missing: Vec<AudioTrack>,
}

#[derive(Serialize)]
pub struct OrphanFile {
    pub id: String,
    pub bytes: u64,
}

/// See [`super::library`].
#[derive(Serialize, Deserialize)]
pub struct LibraryExport {
    pub version: u32,
    pub exported_at: f64,
    pub playback_mode: String,
    /// A playlist ID of the *exporting* server.
    pub active_playlist: Option<String>,
    /// In library order.
    pub tracks: Vec<AudioTrack>,
    pub playlists: Vec<PlaylistExport>,
}

#[derive(Serialize, Deserialize)]
pub struct PlaylistExport {
    #[serde(flatten)]
    pub playlist: Playlist,
    pub track_ids: Vec<String>,
}

pub struct ImportOutcome {
    /// Created or appended to.
    pub playlists: usize,
    pub tracks: usize,
    /// Videos listed in the document that this server has no track for.
    pub missing_ids: Vec<String>,
}

pub enum ReorderOutcome {
    Moved,
    NotInList,
    Failed,
}

#[derive(Debug)]
pub enum PlaylistNameError {
    /// Empty or too long once trimmed.
    Invalid,
    Taken,
    NotFound,
    Failed,
}

/// The outcome of a write whose script checks that the target still exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    Gone,
    /// Already logged.
    Failed,
}

impl WriteOutcome {
    /// Read a guarded script's reply: 1 when written, 0 when the target is gone.
    pub(crate) fn from_script(what: &str, target: &str, result: redis::RedisResult<i64>) -> Self {
        match result {
            Ok(0) => Self::Gone,
            Ok(_) => Self::Written,
            Err(e) => {
                tracing::warn!("Redis error {what} for {target}: {e}");
                Self::Failed
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceState {
    pub device_id: String,
    pub name: String,
    pub status: String,
    pub current_track: Option<AudioTrack>,
    pub position_ms: u64,
    pub connected: bool,
    pub last_update: f64,
}

impl DeviceState {
    /// Every device state change must go through here: position_ms means
    /// "position as of last_update", so advancing last_update alone would
    /// rewind the position clients estimate.
    pub(crate) fn apply(&mut self, upd: DeviceUpdate, now: f64) {
        if upd.position_ms.is_none() {
            self.position_ms = self.estimated_position_ms(now);
        }
        if let Some(s) = upd.status {
            self.status = s;
        }
        if let Some(t) = upd.current_track {
            self.current_track = Some(t);
        }
        if let Some(p) = upd.position_ms {
            self.position_ms = p;
        }
        self.last_update = now;
    }

    /// "stopped" is kept, as it holds back the queue.
    pub(crate) fn set_idle(&mut self, now: f64) {
        let mut upd = DeviceUpdate::new().position(0);
        if self.status != "stopped" {
            upd = upd.status("idle");
        }
        self.apply(upd, now);
    }

    pub(crate) fn clear_track(&mut self, now: f64) {
        self.current_track = None;
        self.set_idle(now);
    }

    /// The state clients see: a waiting command is shown as "queued". Never
    /// stored, so the real state is back if the command expires.
    pub(crate) fn with_pending(mut self, pending: Option<PendingCommand>) -> Self {
        if let Some(cmd) = pending {
            self.status = "queued".to_string();
            self.current_track = Some(cmd.track);
            self.position_ms = cmd.offset_ms;
        } else if self.status == "queued"
            || (self.status == "stopped" && self.current_track.is_none())
        {
            // Stored by an older version, or stopped with its track cleared.
            self.status = "idle".to_string();
        }
        self
    }

    pub fn playback_in_progress(&self) -> bool {
        matches!(self.status.as_str(), "playing" | "paused")
    }

    /// Advanced by the time elapsed while playing, as the web UI's seek bar
    /// does.
    pub fn estimated_position_ms(&self, now: f64) -> u64 {
        if self.status != "playing" {
            return self.position_ms;
        }
        let elapsed_ms = ((now - self.last_update).max(0.0) * 1000.0) as u64;
        let max_ms = self
            .current_track
            .as_ref()
            .map(|t| t.duration.saturating_mul(1000))
            .filter(|&d| d > 0)
            .unwrap_or(u64::MAX);
        self.position_ms.saturating_add(elapsed_ms).min(max_ms)
    }
}

#[derive(Debug, Default)]
pub(crate) struct FailureRecord {
    count: u32,
    last_failure: f64,
    last_offset: u64,
}

impl FailureRecord {
    /// Returns the consecutive count. An advanced position proves a retry
    /// succeeded in between, so it restarts the count.
    pub(crate) fn record(&mut self, offset_ms: u64, now: f64) -> u32 {
        if now - self.last_failure > FAILURE_RESET_SECS || offset_ms > self.last_offset {
            self.count = 0;
        }
        self.count += 1;
        self.last_failure = now;
        self.last_offset = offset_ms;
        self.count
    }
}

#[derive(Serialize)]
pub struct QueueItem {
    /// "{track_id}#{millis}"
    pub entry: String,
    #[serde(flatten)]
    pub track: AudioTrack,
}

/// Kept apart from DeviceState so the queue is never persisted with it.
#[derive(Serialize)]
pub(crate) struct DeviceJson {
    #[serde(flatten)]
    pub(crate) device: DeviceState,
    pub(crate) queue: Vec<QueueItem>,
}

/// Must match DownloadProgress["status"] in the frontend.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    Metadata,
    Downloading,
    Processing,
    Error,
}

/// Must match DownloadProgress["kind"] in the frontend.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadKind {
    Video,
    /// A playlist import that has not expanded yet.
    Playlist,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    /// Not always the video ID (see progress::playlist_progress_key).
    pub id: String,
    pub kind: DownloadKind,
    /// The video or playlist ID until metadata is fetched.
    pub title: String,
    pub status: DownloadStatus,
    /// 0–100
    pub percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// UNIX seconds. Also identifies the entry when an error expires.
    pub started_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCommand {
    pub action: String,
    pub track: AudioTrack,
    #[serde(default)]
    pub offset_ms: u64,
}

#[derive(Deserialize)]
pub struct PlayRequest {
    pub track_id: String,
    pub device_ids: Vec<String>,
}

#[derive(Deserialize)]
pub struct PlayAllRequest {
    pub track_id: String,
}

#[derive(Deserialize)]
pub struct SeekRequest {
    pub position_ms: u64,
}

#[derive(Deserialize)]
pub struct SyncRequest {
    /// Absent means every other registered device.
    #[serde(default)]
    pub device_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct ReorderRequest {
    pub track_id: String,
    /// 0-based, clamped to the end.
    pub new_index: usize,
    /// Omit for the library order.
    #[serde(default)]
    pub playlist: Option<String>,
}

#[derive(Default)]
pub struct DeviceUpdate {
    status: Option<String>,
    current_track: Option<AudioTrack>,
    position_ms: Option<u64>,
}

impl DeviceUpdate {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn status(mut self, s: impl Into<String>) -> Self {
        self.status = Some(s.into());
        self
    }
    pub fn track(mut self, t: AudioTrack) -> Self {
        self.current_track = Some(t);
        self
    }
    pub fn position(mut self, p: u64) -> Self {
        self.position_ms = Some(p);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_json_round_trips_and_tolerates_legacy_entries() {
        let track = AudioTrack {
            title: "配信".into(),
            is_live: true,
            scheduled_start: Some(1_800_000_000.0),
            ..AudioTrack::stub("dQw4w9WgXcQ")
        };
        let restored = AudioTrack::from_redis_json(&track.to_redis_json().unwrap()).unwrap();
        assert!(restored.is_live);
        assert_eq!(restored.scheduled_start, Some(1_800_000_000.0));
        assert!(restored.file_path.is_empty());

        // Entries written before is_live existed must still parse
        let legacy = r#"{"id":"dQw4w9WgXcQ","title":"t","thumbnail":"","duration":10,"channel":"","created_at":1.0,"file_path":"/tmp/a.m4a"}"#;
        let legacy = AudioTrack::from_redis_json(legacy).unwrap();
        assert!(!legacy.is_live);
        assert!(legacy.scheduled_start.is_none());
    }

    #[test]
    fn upcoming_streams_register_as_live_with_their_schedule() {
        let upcoming = json!({
            "title": "Stream",
            "is_live": false,
            "live_status": "is_upcoming",
            "release_timestamp": 1_800_000_000,
        });
        let track = AudioTrack::from_meta("dQw4w9WgXcQ", &upcoming, 1.0, String::new());
        assert!(track.is_live);
        assert_eq!(track.scheduled_start, Some(1_800_000_000.0));

        let on_air = json!({ "is_live": true, "live_status": "is_live" });
        assert!(AudioTrack::extract_is_live(&on_air));
        assert!(AudioTrack::extract_scheduled_start(&on_air).is_none());

        let was_live = json!({
            "is_live": false,
            "live_status": "was_live",
            "release_timestamp": 1_700_000_000,
        });
        assert!(!AudioTrack::extract_is_live(&was_live));
        assert!(AudioTrack::extract_scheduled_start(&was_live).is_none());
    }

    #[test]
    fn duration_is_read_from_both_forms_yt_dlp_reports() {
        let secs = |v: Value| AudioTrack::extract_duration(&json!({ "duration": v }));
        assert_eq!(secs(json!(213)), 213);
        assert_eq!(secs(json!(213.4)), 213);
        assert_eq!(AudioTrack::extract_duration(&json!({})), 0);
        assert_eq!(secs(Value::Null), 0);
        assert_eq!(secs(json!(-5.0)), 0);
        assert_eq!(secs(json!("3:33")), 0);
    }

    #[test]
    fn every_token_form_reads_back_its_id_marker_and_start_offset() {
        const ID: &str = "dQw4w9WgXcQ";
        // (token, auto-continued, start offset); a bare ID is a legacy token
        for (token, auto, start_ms) in [
            (ID.to_string(), false, 0),
            (new_token(ID), false, 0),
            (auto_token(ID), true, 0),
            (with_start_offset(&new_token(ID), 90_000), false, 90_000),
            (with_start_offset(&auto_token(ID), 5_000), true, 5_000),
        ] {
            assert_eq!(token_track_id(&token), ID, "{token}");
            assert_eq!(is_auto_token(&token), auto, "{token}");
            assert_eq!(token_start_offset(&token), start_ms, "{token}");
        }

        let token = new_token(ID);
        assert_eq!(with_start_offset(&token, 0), token);
    }

    /// A device playing a 10-second track at position 5s with last_update 100.0.
    fn playing_device() -> DeviceState {
        DeviceState {
            device_id: "d".into(),
            name: "n".into(),
            status: "playing".into(),
            current_track: Some(AudioTrack {
                duration: 10,
                ..AudioTrack::stub("dQw4w9WgXcQ")
            }),
            position_ms: 5_000,
            connected: true,
            last_update: 100.0,
        }
    }

    #[test]
    fn the_estimate_only_moves_while_playing_and_clamps_to_duration() {
        let mut dev = playing_device();
        assert_eq!(dev.estimated_position_ms(102.0), 7_000);
        assert_eq!(dev.estimated_position_ms(200.0), 10_000);

        dev.status = "paused".into();
        assert_eq!(dev.estimated_position_ms(300.0), 5_000);
    }

    #[test]
    fn apply_keeps_position_consistent_with_last_update() {
        let mut dev = playing_device();
        dev.apply(DeviceUpdate::new(), 102.0);
        assert_eq!(dev.position_ms, 7_000);
        assert_eq!(dev.last_update, 102.0);

        let mut dev = playing_device();
        dev.apply(DeviceUpdate::new().position(1_000), 102.0);
        assert_eq!(dev.position_ms, 1_000);
        assert_eq!(dev.last_update, 102.0);
    }

    #[test]
    fn failure_record_counts_consecutive_failures() {
        let mut rec = FailureRecord::default();

        assert_eq!(rec.record(5_000, 100.0), 1);
        assert_eq!(rec.record(5_000, 105.0), 2);
        assert_eq!(rec.record(5_000, 110.0), 3);

        assert_eq!(rec.record(30_000, 115.0), 1);
        assert_eq!(rec.record(0, 120.0), 2);
        assert_eq!(rec.record(0, 120.0 + FAILURE_RESET_SECS + 1.0), 1);
    }
}
