//! Per-device state: what each Echo is playing, its pending command, and its Up
//! Next queue.

use super::model::{
    AudioTrack, DeviceJson, DeviceState, DeviceUpdate, PendingCommand, QueueItem, WriteOutcome,
};
use super::{
    AppState, REDIS_KEY_DEVICES, new_token, now_f64, pending_key, queue_key, token_track_id,
};
use super::{redis_or, warn_redis};
use redis::AsyncCommands;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

const PENDING_TTL_SECS: u64 = 600;

/// Store a pending command only while the device is still registered.
/// KEYS: devices hash, pending key. ARGV: device id, command JSON, TTL.
/// Returns 1 when stored, 0 when the device is unknown.
static QUEUE_PLAY_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r"
        if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then
            return 0
        end
        redis.call('SET', KEYS[2], ARGV[2], 'EX', ARGV[3])
        return 1
        ",
    )
});

/// Append to an Up Next queue only while the device is still registered, as
/// RPUSH would create a queue for a deleted one.
/// KEYS: devices hash, queue key. ARGV: device id, queue entry.
/// Returns 1 when appended, 0 when the device is unknown.
static PUSH_QUEUE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r"
        if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then
            return 0
        end
        redis.call('RPUSH', KEYS[2], ARGV[2])
        return 1
        ",
    )
});

impl AppState {
    pub(crate) async fn write_device(&self, dev: &DeviceState) {
        let id = &dev.device_id;
        let json_str = match serde_json::to_string(dev) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("Failed to serialize device {id}: {e}");
                return;
            }
        };
        let mut conn = self.redis.clone();
        warn_redis!(
            "writing device {id}",
            conn.hset(REDIS_KEY_DEVICES, id, json_str).await
        );
    }

    async fn try_get_device(&self, device_id: &str) -> redis::RedisResult<Option<DeviceState>> {
        let mut conn = self.redis.clone();
        let json_str: Option<String> = conn.hget(REDIS_KEY_DEVICES, device_id).await?;
        Ok(json_str.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub async fn get_device(&self, device_id: &str) -> Option<DeviceState> {
        redis_or!(
            "reading device {device_id}",
            self.try_get_device(device_id).await,
            None
        )
    }

    /// The device as clients see it (see [`DeviceState::with_pending`]).
    pub async fn device_view(&self, device_id: &str) -> Option<DeviceState> {
        let dev = self.get_device(device_id).await?;
        Some(dev.with_pending(self.peek_pending(device_id).await))
    }

    pub(crate) async fn all_devices(&self) -> HashMap<String, DeviceState> {
        let mut conn = self.redis.clone();
        let all: HashMap<String, String> = redis_or!(
            "listing devices",
            conn.hgetall(REDIS_KEY_DEVICES).await,
            HashMap::new()
        );
        all.into_iter()
            .filter_map(|(k, s)| serde_json::from_str(&s).ok().map(|d| (k, d)))
            .collect()
    }

    pub async fn device_ids(&self) -> redis::RedisResult<Vec<String>> {
        let mut conn = self.redis.clone();
        conn.hkeys(REDIS_KEY_DEVICES).await
    }

    /// Does nothing when the read fails, so a stored device is never blanked.
    pub async fn register_device(&self, device_id: &str, name: &str) {
        let stored = match self.try_get_device(device_id).await {
            Ok(stored) => stored,
            Err(e) => {
                tracing::warn!("Redis error reading device {device_id}: {e}");
                return;
            }
        };
        let now = now_f64();
        let mut dev = stored.unwrap_or_else(|| DeviceState {
            device_id: device_id.to_string(),
            name: name.to_string(),
            status: "idle".to_string(),
            current_track: None,
            position_ms: 0,
            connected: true,
            last_update: now,
        });
        dev.connected = true;
        dev.apply(DeviceUpdate::new(), now);
        self.write_device(&dev).await;
    }

    /// Returns false if the device is not registered.
    pub async fn update_device(&self, device_id: &str, upd: DeviceUpdate) -> bool {
        let Some(mut dev) = self.get_device(device_id).await else {
            return false;
        };
        dev.apply(upd, now_f64());
        self.write_device(&dev).await;
        true
    }

    pub async fn device_exists(&self, device_id: &str) -> bool {
        let mut conn = self.redis.clone();
        redis_or!(
            "checking device {device_id}",
            conn.hexists(REDIS_KEY_DEVICES, device_id).await,
            false
        )
    }

    /// Record the reported stop position, moving "playing" to "paused". Ignored
    /// for a track the device has already moved on from.
    pub async fn pause_if_playing(&self, device_id: &str, track_id: &str, offset_ms: u64) {
        let Some(mut dev) = self.get_device(device_id).await else {
            return;
        };
        if dev.current_track.as_ref().is_none_or(|t| t.id != track_id) {
            return;
        }
        let mut upd = DeviceUpdate::new().position(offset_ms);
        if dev.status == "playing" {
            upd = upd.status("paused");
        }
        dev.apply(upd, now_f64());
        self.write_device(&dev).await;
    }

    /// Mark a device stopped and drop its waiting command. The skill cannot
    /// stop an Echo directly, so the current track plays out and nothing
    /// follows it. Returns false if the device is not registered.
    pub async fn stop_device(&self, device_id: &str) -> bool {
        self.clear_pending(device_id).await;
        self.update_device(device_id, DeviceUpdate::new().status("stopped"))
            .await
    }

    /// The finished track is remembered.
    pub async fn mark_idle(&self, device_id: &str) {
        if let Some(mut dev) = self.get_device(device_id).await {
            dev.set_idle(now_f64());
            self.write_device(&dev).await;
        }
    }

    pub async fn is_stopped(&self, device_id: &str) -> bool {
        self.get_device(device_id)
            .await
            .is_some_and(|d| d.status == "stopped")
    }

    /// Returns false if the device was not registered.
    pub async fn remove_device(&self, device_id: &str) -> bool {
        let mut conn = self.redis.clone();
        let removed: i64 = redis_or!(
            "deleting device {device_id}",
            conn.hdel(REDIS_KEY_DEVICES, device_id).await,
            0
        );
        if removed == 0 {
            return false;
        }
        self.clear_pending(device_id).await;
        self.clear_queue(device_id).await;
        self.clear_playback_failures(device_id).await;
        true
    }

    /// Returns the consecutive failure count for this track, including this
    /// one.
    pub async fn record_playback_failure(
        &self,
        device_id: &str,
        track_id: &str,
        offset_ms: u64,
    ) -> u32 {
        self.playback_failures
            .lock()
            .await
            .entry(device_id.to_string())
            .or_default()
            .entry(track_id.to_string())
            .or_default()
            .record(offset_ms, now_f64())
    }

    pub async fn clear_playback_failures(&self, device_id: &str) {
        self.playback_failures.lock().await.remove(device_id);
    }

    /// Every device as clients see it, with its Up Next queue.
    pub async fn devices_json(&self) -> Value {
        let devices = self.all_devices().await;
        if devices.is_empty() {
            return Value::Object(serde_json::Map::new());
        }

        let mut queues = self.queues_for(devices.keys()).await;
        let mut pending = self.pending_for(devices.keys()).await;
        let tracks = self.fetch_tracks_for(queues.values().flatten()).await;

        let mut map = serde_json::Map::new();
        for (id, dev) in devices {
            let queue: Vec<QueueItem> = queues
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                // peek_queue cleans these up later
                .filter_map(|entry| {
                    let track = tracks.get(token_track_id(&entry)).cloned()?;
                    Some(QueueItem { entry, track })
                })
                .collect();
            let device = dev.with_pending(pending.remove(&id));
            match serde_json::to_value(DeviceJson { device, queue }) {
                Ok(v) => {
                    map.insert(id, v);
                }
                Err(e) => tracing::warn!("Failed to serialize device {id}: {e}"),
            }
        }
        Value::Object(map)
    }

    pub(super) async fn queues_for(
        &self,
        device_ids: impl Iterator<Item = &String>,
    ) -> HashMap<String, Vec<String>> {
        let ids: Vec<&String> = device_ids.collect();
        let mut pipe = redis::pipe();
        for id in &ids {
            pipe.lrange(queue_key(id), 0, -1);
        }
        let mut conn = self.redis.clone();
        let queues: Vec<Vec<String>> = redis_or!(
            "reading device queues",
            pipe.query_async(&mut conn).await,
            vec![Vec::new(); ids.len()]
        );
        ids.into_iter().cloned().zip(queues).collect()
    }

    async fn pending_for(
        &self,
        device_ids: impl Iterator<Item = &String>,
    ) -> HashMap<String, PendingCommand> {
        let ids: Vec<&String> = device_ids.collect();
        // MGET without keys is an error.
        if ids.is_empty() {
            return HashMap::new();
        }
        let keys: Vec<String> = ids.iter().map(|id| pending_key(id)).collect();
        let mut conn = self.redis.clone();
        let commands: Vec<Option<String>> = redis_or!(
            "reading pending commands",
            conn.mget(&keys).await,
            Vec::new()
        );
        ids.into_iter()
            .zip(commands)
            .filter_map(|(id, s)| Some((id.clone(), serde_json::from_str(&s?).ok()?)))
            .collect()
    }

    /// Update the copy each device state holds of its current track, which is
    /// what a resume plays.
    pub(crate) async fn refresh_current_tracks(&self, tracks: &[AudioTrack]) {
        let updated = |dev: &DeviceState| {
            let current = dev.current_track.as_ref()?;
            tracks.iter().find(|t| t.id == current.id).cloned()
        };
        if tracks.is_empty() {
            return;
        }
        for (device_id, listed) in self.all_devices().await {
            if updated(&listed).is_none() {
                continue;
            }
            // Re-read just before writing, as update_device does.
            if let Some(mut dev) = self.get_device(&device_id).await
                && let Some(track) = updated(&dev)
            {
                dev.current_track = Some(track);
                self.write_device(&dev).await;
            }
        }
    }

    pub async fn queue_play(
        &self,
        device_id: &str,
        track: AudioTrack,
        offset_ms: u64,
    ) -> WriteOutcome {
        let cmd = PendingCommand {
            action: "play".to_string(),
            track,
            offset_ms,
        };
        let json_str = match serde_json::to_string(&cmd) {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!("Failed to serialize pending command for {device_id}: {e}");
                return WriteOutcome::Failed;
            }
        };
        let mut conn = self.redis.clone();
        let result = QUEUE_PLAY_SCRIPT
            .key(REDIS_KEY_DEVICES)
            .key(pending_key(device_id))
            .arg(device_id)
            .arg(json_str)
            .arg(PENDING_TTL_SECS)
            .invoke_async(&mut conn)
            .await;
        let outcome = WriteOutcome::from_script("queueing play", device_id, result);
        if outcome == WriteOutcome::Written {
            self.clear_playback_failures(device_id).await;
        }
        outcome
    }

    pub async fn take_pending(&self, device_id: &str) -> Option<PendingCommand> {
        let mut conn = self.redis.clone();
        let result = conn
            .get_del::<_, Option<String>>(pending_key(device_id))
            .await;
        Self::parse_pending(device_id, result)
    }

    pub async fn peek_pending(&self, device_id: &str) -> Option<PendingCommand> {
        let mut conn = self.redis.clone();
        let result = conn.get::<_, Option<String>>(pending_key(device_id)).await;
        Self::parse_pending(device_id, result)
    }

    /// Drop the waiting command and show the device as idle. Returns false if
    /// there was none.
    pub async fn cancel_pending(&self, device_id: &str) -> bool {
        if !self.clear_pending(device_id).await {
            return false;
        }
        if let Some(mut dev) = self.get_device(device_id).await {
            dev.clear_track(now_f64());
            self.write_device(&dev).await;
        }
        true
    }

    /// Drop the waiting command. Returns whether there was one.
    pub async fn clear_pending(&self, device_id: &str) -> bool {
        let mut conn = self.redis.clone();
        redis_or!(
            "clearing pending for {device_id}",
            conn.del::<_, i64>(pending_key(device_id)).await,
            0
        ) > 0
    }

    pub async fn push_queue(&self, device_id: &str, track_id: &str) -> WriteOutcome {
        let mut conn = self.redis.clone();
        let result = PUSH_QUEUE_SCRIPT
            .key(REDIS_KEY_DEVICES)
            .key(queue_key(device_id))
            .arg(device_id)
            .arg(new_token(track_id))
            .invoke_async(&mut conn)
            .await;
        WriteOutcome::from_script("pushing queue", device_id, result)
    }

    /// The front of the queue as (entry, track). Entries whose track is
    /// confirmed deleted are dropped on the way.
    pub async fn peek_queue(&self, device_id: &str) -> Option<(String, AudioTrack)> {
        let mut conn = self.redis.clone();
        loop {
            let front: Option<String> = redis_or!(
                "reading queue for {device_id}",
                conn.lindex(queue_key(device_id), 0).await,
                None
            );
            let entry = front?;
            match self.try_get_track(token_track_id(&entry)).await {
                Ok(Some(track)) => return Some((entry, track)),
                Ok(None) => {
                    // Don't loop if the removal failed
                    if !self.remove_queue_entry(device_id, &entry).await {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
    }

    /// Returns false if not found.
    pub async fn remove_queue_entry(&self, device_id: &str, entry: &str) -> bool {
        let mut conn = self.redis.clone();
        redis_or!(
            "removing queue entry for {device_id}",
            conn.lrem::<_, _, i64>(queue_key(device_id), 1, entry).await,
            0
        ) > 0
    }

    pub async fn clear_queue(&self, device_id: &str) {
        let mut conn = self.redis.clone();
        warn_redis!(
            "clearing queue for {device_id}",
            conn.del(queue_key(device_id)).await
        );
    }

    fn parse_pending(
        device_id: &str,
        result: redis::RedisResult<Option<String>>,
    ) -> Option<PendingCommand> {
        let json_str = match result {
            Ok(Some(s)) => s,
            Ok(None) => return None,
            Err(e) => {
                tracing::warn!("Redis error reading pending for {device_id}: {e}");
                return None;
            }
        };
        match serde_json::from_str(&json_str) {
            Ok(cmd) => Some(cmd),
            Err(e) => {
                tracing::warn!("Discarding unparsable pending command for {device_id}: {e}");
                None
            }
        }
    }
}
