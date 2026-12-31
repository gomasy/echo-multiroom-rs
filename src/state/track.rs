//! The audio library: registration, ordering, and choosing what plays next.

use super::download::ExtractSlot;
use super::matching::{EXACT, best_scored, fold, match_score};
use super::model::{AudioTrack, ReorderOutcome};
use super::upload::track_from_upload;
use super::url::{is_track_id, is_upload_id, watch_url};
use super::ytdlp::fetch_metadata;
use super::{
    AUDIO_EXT, AppState, PendingCommand, REDIS_KEY_TRACKS, REDIS_KEY_TRACKS_ORDER,
    REDIS_PENDING_PREFIX, now_f64, playlist_key, queue_key, since_epoch, token_track_id,
};
use super::{redis_or, warn_redis};
use redis::AsyncCommands;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::UNIX_EPOCH;

impl AppState {
    pub async fn get_track(&self, id: &str) -> Option<AudioTrack> {
        self.try_get_track(id).await.ok().flatten()
    }

    /// For callers that must tell a deleted track from a Redis error.
    pub(crate) async fn try_get_track(&self, id: &str) -> redis::RedisResult<Option<AudioTrack>> {
        let mut conn = self.redis.clone();
        let json_str: Option<String> = conn.hget(REDIS_KEY_TRACKS, id).await?;
        Ok(json_str.and_then(|s| AudioTrack::from_redis_json(&s)))
    }

    /// Returns how many were deleted. The reference sweeps run once for the
    /// whole set.
    pub async fn remove_tracks(&self, ids: &[String]) -> usize {
        let mut claimed: Vec<(&str, Arc<ExtractSlot>)> = Vec::new();
        for id in ids {
            if let Some(slot) = self.unregister_track(id).await {
                claimed.push((id.as_str(), slot));
            }
        }
        if claimed.is_empty() {
            return 0;
        }

        let removed: HashSet<&str> = claimed.iter().map(|(id, _)| *id).collect();
        self.forget_references(&removed).await;
        for (id, slot) in &claimed {
            self.release_extract_slot(id, slot).await;
        }
        removed.len()
    }

    /// Delete one track's cache file and registration, leaving its references
    /// for [`Self::forget_references`]. None when not registered.
    ///
    /// The extract slot comes back still held, so a re-download cannot register
    /// underneath that sweep; the caller releases it.
    async fn unregister_track(&self, id: &str) -> Option<Arc<ExtractSlot>> {
        // Marking the slot of an unregistered video would cancel its first
        // download.
        self.get_track(id).await?;

        let slot = self.extract_slot(id).await;
        slot.mark_deleted();
        let Some(track) = self.get_track(id).await else {
            self.release_extract_slot(id, &slot).await;
            return None;
        };
        let file = (!track.file_path.is_empty()).then(|| Path::new(&track.file_path));
        self.delete_track_registration(id, file).await;
        Some(slot)
    }

    pub(super) async fn write_track(&self, track: &AudioTrack) -> Result<(), String> {
        let json_str = track
            .to_redis_json()
            .map_err(|e| format!("Failed to serialize track: {e}"))?;
        let mut conn = self.redis.clone();
        conn.hset(REDIS_KEY_TRACKS, &track.id, json_str)
            .await
            .map_err(|e| format!("Failed to store track: {e}"))
    }

    /// File first: if the HDEL empties the tracks key,
    /// restore_tracks_if_missing would rebuild the track from a surviving file.
    pub(super) async fn delete_track_registration(&self, id: &str, file: Option<&Path>) {
        if let Some(path) = file {
            let _ = tokio::fs::remove_file(path).await;
        }
        let mut conn = self.redis.clone();
        warn_redis!("deleting track {id}", conn.hdel(REDIS_KEY_TRACKS, id).await);
    }

    async fn forget_references(&self, ids: &HashSet<&str>) {
        self.unlink_from_order_and_playlists(ids).await;
        self.clear_pending_referencing(ids).await;
        self.detach_from_devices(ids).await;
    }

    async fn unlink_from_order_and_playlists(&self, ids: &HashSet<&str>) {
        let _guard = self.order_lock.lock().await;
        let playlists = self.playlists().await;

        let mut pipe = redis::pipe();
        for id in ids {
            pipe.lrem(REDIS_KEY_TRACKS_ORDER, 0, *id).ignore();
            for playlist in &playlists {
                pipe.lrem(playlist_key(&playlist.id), 0, *id).ignore();
            }
        }
        let mut conn = self.redis.clone();
        let count = ids.len();
        warn_redis!(
            "unlinking {count} deleted track(s)",
            pipe.query_async(&mut conn).await
        );
    }

    async fn clear_pending_referencing(&self, ids: &HashSet<&str>) {
        let keys = self.pending_keys().await;
        if keys.is_empty() {
            return;
        }

        let mut conn = self.redis.clone();
        let commands: Vec<Option<String>> = redis_or!(
            "reading pending commands",
            conn.mget(&keys).await,
            Vec::new()
        );

        let mut pipe = redis::pipe();
        let mut cleared = 0;
        for (key, json_str) in keys.iter().zip(commands) {
            if json_str
                .and_then(|s| serde_json::from_str::<PendingCommand>(&s).ok())
                .is_some_and(|cmd| ids.contains(cmd.track.id.as_str()))
            {
                pipe.del(key).ignore();
                cleared += 1;
            }
        }
        if cleared > 0 {
            warn_redis!(
                "clearing {cleared} pending command(s)",
                pipe.query_async(&mut conn).await
            );
        }
    }

    /// A partial scan is returned as-is: a short result only leaves stale
    /// entries behind.
    async fn pending_keys(&self) -> Vec<String> {
        let mut conn = self.redis.clone();
        let pattern = format!("{REDIS_PENDING_PREFIX}:*");
        let mut iter = match conn.scan_match::<_, String>(&pattern).await {
            Ok(iter) => iter,
            Err(e) => {
                tracing::warn!("Redis error scanning pending commands: {e}");
                return Vec::new();
            }
        };
        let mut keys = Vec::new();
        while let Some(key) = iter.next_item().await {
            match key {
                Ok(key) => keys.push(key),
                Err(e) => {
                    tracing::warn!("Redis error scanning pending commands: {e}");
                    break;
                }
            }
        }
        keys
    }

    async fn detach_from_devices(&self, ids: &HashSet<&str>) {
        let devices = self.all_devices().await;
        if devices.is_empty() {
            return;
        }
        let queues = self.queues_for(devices.keys()).await;

        let mut pipe = redis::pipe();
        let mut stale = 0;
        for (device_id, entries) in &queues {
            for entry in entries.iter().filter(|e| ids.contains(token_track_id(e))) {
                pipe.lrem(queue_key(device_id), 0, entry).ignore();
                stale += 1;
            }
        }
        if stale > 0 {
            let mut conn = self.redis.clone();
            warn_redis!(
                "removing {stale} stale queue entry/entries",
                pipe.query_async(&mut conn).await
            );
        }

        for mut dev in devices.into_values() {
            if dev
                .current_track
                .as_ref()
                .is_some_and(|t| ids.contains(t.id.as_str()))
            {
                dev.current_track = None;
                dev.status = "idle".to_string();
                self.write_device(&dev).await;
            }
        }
    }

    /// In saved order; tracks not in the order list follow, newest first.
    pub async fn list_tracks(&self) -> Vec<AudioTrack> {
        redis_or!("reading tracks", self.try_list_tracks().await, Vec::new())
    }

    pub(super) async fn try_list_tracks(&self) -> redis::RedisResult<Vec<AudioTrack>> {
        let mut pipe = redis::pipe();
        pipe.hgetall(REDIS_KEY_TRACKS)
            .lrange(REDIS_KEY_TRACKS_ORDER, 0, -1);
        let mut conn = self.redis.clone();
        let (all, order): (HashMap<String, String>, Vec<String>) =
            pipe.query_async(&mut conn).await?;
        let mut by_id: HashMap<String, AudioTrack> = all
            .values()
            .filter_map(|s| AudioTrack::from_redis_json(s))
            .map(|t| (t.id.clone(), t))
            .collect();
        let mut tracks: Vec<AudioTrack> = order.iter().filter_map(|id| by_id.remove(id)).collect();

        let mut rest: Vec<AudioTrack> = by_id.into_values().collect();
        rest.sort_by(|a, b| {
            b.created_at
                .total_cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        tracks.extend(rest);
        Ok(tracks)
    }

    /// Tracks no playlist holds, in library order.
    pub async fn unfiled_tracks(&self) -> Vec<AudioTrack> {
        let (mut tracks, filed) = tokio::join!(self.list_tracks(), self.filed_track_ids());
        tracks.retain(|t| !filed.contains(&t.id));
        tracks
    }

    /// Within the playlist, or the library without one.
    pub async fn reorder_track(
        &self,
        playlist_id: Option<&str>,
        track_id: &str,
        new_index: usize,
    ) -> ReorderOutcome {
        let _guard = self.order_lock.lock().await;
        let (key, ids) = match playlist_id {
            Some(pid) => {
                let mut ids = self.playlist_track_ids(pid).await;
                if !move_id(&mut ids, track_id, new_index) {
                    return ReorderOutcome::NotInList;
                }
                (playlist_key(pid), ids)
            }
            None => {
                // Edited as stored, not rebuilt from list_tracks, so import
                // placeholders survive.
                let Ok(stored) = self.try_track_order().await else {
                    return ReorderOutcome::Failed;
                };
                // `new_index` counts within the library view.
                let listed: Vec<String> = self
                    .unfiled_tracks()
                    .await
                    .into_iter()
                    .map(|t| t.id)
                    .collect();
                let Some(ids) = move_in_library_order(stored, &listed, track_id, new_index) else {
                    return ReorderOutcome::NotInList;
                };
                (REDIS_KEY_TRACKS_ORDER.to_string(), ids)
            }
        };

        if self.write_order_list(&key, &ids).await {
            ReorderOutcome::Moved
        } else {
            ReorderOutcome::Failed
        }
    }

    /// Replace an order list atomically. Callers hold `order_lock`. Returns
    /// whether the list was written.
    pub(super) async fn write_order_list(&self, key: &str, ids: &[String]) -> bool {
        // RPUSH with no values is an error.
        let mut pipe = redis::pipe();
        pipe.atomic().del(key);
        if !ids.is_empty() {
            pipe.rpush(key, ids);
        }
        let mut conn = self.redis.clone();
        redis_or!(
            "writing the order list {key}",
            pipe.query_async::<()>(&mut conn).await.map(|()| true),
            false
        )
    }

    /// Put `video_id` back where `snapshot` had it, as a download prepends.
    pub(crate) async fn restore_order_position(&self, video_id: &str, snapshot: &[String]) {
        let _guard = self.order_lock.lock().await;
        let Ok(mut current) = self.try_track_order().await else {
            return;
        };
        current.retain(|id| id != video_id);
        current.insert(
            anchored_index(&current, snapshot, video_id),
            video_id.to_string(),
        );
        self.write_order_list(REDIS_KEY_TRACKS_ORDER, &current)
            .await;
    }

    /// Replace the library order with `edit`'s result. A failed read aborts
    /// rather than writing back a partial list.
    pub(crate) async fn rewrite_track_order(
        &self,
        edit: impl FnOnce(Vec<String>) -> Vec<String>,
    ) -> Option<usize> {
        let _guard = self.order_lock.lock().await;
        let current = self.try_track_order().await.ok()?;
        let ids = edit(current);
        self.write_order_list(REDIS_KEY_TRACKS_ORDER, &ids)
            .await
            .then_some(ids.len())
    }

    /// Includes import placeholders. Callers that write the list back use
    /// `try_track_order`.
    pub(crate) async fn track_order(&self) -> Vec<String> {
        self.try_track_order().await.unwrap_or_default()
    }

    async fn try_track_order(&self) -> redis::RedisResult<Vec<String>> {
        let mut conn = self.redis.clone();
        conn.lrange(REDIS_KEY_TRACKS_ORDER, 0, -1)
            .await
            .inspect_err(|e| tracing::warn!("Redis error reading track order: {e}"))
    }

    /// Searches the whole library, whatever the playback scope.
    pub async fn find_track(&self, query: &str) -> Option<AudioTrack> {
        let folded = fold(query);
        best_scored(self.list_tracks().await, |track| {
            track_score(track, &folded)
        })
    }

    /// Rebuild a missing tracks key in the background from the audio_cache
    /// filenames.
    pub async fn restore_tracks_if_missing(self: &Arc<Self>) {
        let mut conn = self.redis.clone();
        match conn.exists::<_, bool>(REDIS_KEY_TRACKS).await {
            Ok(false) => {}
            Ok(true) => return,
            Err(e) => {
                tracing::warn!("Redis error checking tracks key: {e}");
                return;
            }
        }

        if self.restoring.swap(true, Ordering::SeqCst) {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            // Cleared on drop, so a panic or early return cannot latch the flag.
            let _guard = RestoreGuard(&state);
            let cache_dir = state.cache_dir.clone();
            let cached = tokio::task::spawn_blocking(move || cached_video_ids(&cache_dir))
                .await
                .unwrap_or_default();
            if cached.is_empty() {
                return;
            }
            tracing::info!(
                "Tracks key missing: restoring {} track(s) from audio_cache",
                cached.len()
            );
            // Written in one step at the end: a partly filled key would keep an
            // interrupted restore from ever resuming.
            let mut pipe = redis::pipe();
            pipe.atomic();
            for (video_id, path) in cached {
                let track = state.refetch_track_metadata(&video_id, &path).await;
                match track.to_redis_json() {
                    Ok(s) => {
                        pipe.hset_nx(REDIS_KEY_TRACKS, &video_id, s).ignore();
                    }
                    Err(e) => tracing::warn!("Failed to serialize restored track {video_id}: {e}"),
                }
            }
            let mut conn = state.redis.clone();
            warn_redis!("restoring tracks", pipe.query_async(&mut conn).await);
            state.broadcast_tracks();
            tracing::info!("Track restore finished");
        });
    }

    /// A video that is gone keeps its ID as the title; its file still plays.
    async fn refetch_track_metadata(&self, video_id: &str, path: &Path) -> AudioTrack {
        if is_upload_id(video_id) {
            return track_from_upload(video_id, path, file_mtime_f64(path)).await;
        }
        let meta = match watch_url(video_id) {
            Some(url) => fetch_metadata(&url, None).await.unwrap_or_else(|e| {
                tracing::warn!("Metadata refetch failed for {video_id}: {e}");
                Value::Null
            }),
            None => Value::Null,
        };

        AudioTrack::from_meta(
            video_id,
            &meta,
            file_mtime_f64(path),
            path.to_string_lossy().to_string(),
        )
    }

    async fn view_tracks(&self, playlist_id: Option<&str>) -> Vec<AudioTrack> {
        match playlist_id {
            Some(pid) => self.list_playlist_tracks(pid).await,
            None => self.unfiled_tracks().await,
        }
    }

    /// The active playlist's tracks, or the whole library.
    async fn active_scope_tracks(&self) -> Vec<AudioTrack> {
        match self.active_playlist().await {
            Some(pid) => self.list_playlist_tracks(&pid).await,
            None => self.list_tracks().await,
        }
    }

    /// What the playback mode plays after the current track, skipping tracks
    /// `eligible` rejects.
    pub async fn auto_next_track(
        &self,
        current_id: &str,
        eligible: impl Fn(&AudioTrack) -> bool,
    ) -> Option<AudioTrack> {
        let mode = self.playback_mode().await;
        match mode.as_str() {
            "repeat_one" => return self.get_track(current_id).await,
            "loop" | "shuffle" => {}
            _ => return None, // "off": no auto-play
        }
        let mut tracks = self.active_scope_tracks().await;
        // The current track stays so the loop keeps its position
        tracks.retain(|t| t.id == current_id || eligible(t));
        if mode == "loop" {
            neighbor_track(&tracks, current_id, 1)
        } else {
            random_track_from(tracks, current_id)
        }
    }

    /// For an explicit "next", which advances in order even when the mode is
    /// "off".
    pub async fn skip_next_track(&self, current_id: &str) -> Option<AudioTrack> {
        let tracks = self.active_scope_tracks().await;
        if self.playback_mode().await == "shuffle" {
            random_track_from(tracks, current_id)
        } else {
            neighbor_track(&tracks, current_id, 1)
        }
    }

    pub async fn skip_prev_track(&self, current_id: &str) -> Option<AudioTrack> {
        neighbor_track(&self.active_scope_tracks().await, current_id, -1)
    }

    /// `page` is 1-based. Returns the page and the total count.
    pub async fn list_tracks_page(
        &self,
        playlist_id: Option<&str>,
        page: usize,
        per_page: usize,
        filter: Option<&str>,
    ) -> (Vec<AudioTrack>, usize) {
        let tracks = self.view_tracks(playlist_id).await;
        let tracks = match filter {
            Some(q) => {
                let q = q.to_lowercase();
                tracks
                    .into_iter()
                    .filter(|t| {
                        t.title.to_lowercase().contains(&q) || t.channel.to_lowercase().contains(&q)
                    })
                    .collect()
            }
            None => tracks,
        };
        let total = tracks.len();
        let start = page.saturating_sub(1).saturating_mul(per_page);
        let items = tracks.into_iter().skip(start).take(per_page).collect();
        (items, total)
    }

    /// By track ID. References (queue entries or bare IDs) naming no track are
    /// absent.
    pub(crate) async fn fetch_tracks_for(
        &self,
        entries: impl Iterator<Item = &String>,
    ) -> HashMap<String, AudioTrack> {
        let mut ids: Vec<&str> = entries.map(|e| token_track_id(e)).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return HashMap::new();
        }

        let mut conn = self.redis.clone();
        let vals: Vec<Option<String>> = redis_or!(
            "resolving queue tracks",
            conn.hmget(REDIS_KEY_TRACKS, &ids).await,
            Vec::new()
        );
        ids.into_iter()
            .zip(vals)
            .filter_map(|(id, v)| {
                let track = v.and_then(|s| AudioTrack::from_redis_json(&s))?;
                Some((id.to_string(), track))
            })
            .collect()
    }
}

struct RestoreGuard<'a>(&'a AppState);

impl Drop for RestoreGuard<'_> {
    fn drop(&mut self) {
        self.0.restoring.store(false, Ordering::SeqCst);
    }
}

/// The next (dir=1) or previous (dir=-1) track, wrapping. If current_id is not
/// found, the first or last.
fn neighbor_track(tracks: &[AudioTrack], current_id: &str, dir: isize) -> Option<AudioTrack> {
    if tracks.is_empty() {
        return None;
    }
    let len = tracks.len() as isize;
    let idx = match tracks.iter().position(|t| t.id == current_id) {
        Some(i) => (i as isize + dir).rem_euclid(len),
        None if dir >= 0 => 0,
        None => len - 1,
    };
    tracks.get(idx as usize).cloned()
}

/// Excludes current_id unless it is the only track.
fn random_track_from(mut tracks: Vec<AudioTrack>, current_id: &str) -> Option<AudioTrack> {
    if tracks.len() > 1 {
        tracks.retain(|t| t.id != current_id);
    }
    if tracks.is_empty() {
        return None;
    }
    // Random enough for picking a track
    let nanos = since_epoch().subsec_nanos() as usize;
    Some(tracks.swap_remove(nanos % tracks.len()))
}

/// Move `id` to `new_index` (clamped to the end). False when `ids` lacks it.
pub(super) fn move_id(ids: &mut Vec<String>, id: &str, new_index: usize) -> bool {
    let Some(pos) = ids.iter().position(|x| x == id) else {
        return false;
    };
    let id = ids.remove(pos);
    ids.insert(new_index.min(ids.len()), id);
    true
}

/// The stored library order after moving `track_id` to `new_index` of
/// `listed` (what the client sees). `stored` may hold placeholders, so the
/// index is resolved via the neighbouring listed track.
fn move_in_library_order(
    mut stored: Vec<String>,
    listed: &[String],
    track_id: &str,
    new_index: usize,
) -> Option<Vec<String>> {
    if !listed.iter().any(|id| id == track_id) {
        return None;
    }
    let known: HashSet<&str> = stored.iter().map(String::as_str).collect();
    let unordered: Vec<String> = listed
        .iter()
        .filter(|id| !known.contains(id.as_str()))
        .cloned()
        .collect();
    stored.extend(unordered);
    stored.retain(|id| id != track_id);

    let others: Vec<&String> = listed.iter().filter(|id| *id != track_id).collect();
    let at = match others.get(new_index) {
        Some(next) => stored.iter().position(|id| id == *next),
        None => others
            .last()
            .and_then(|last| stored.iter().position(|id| id == *last))
            .map(|i| i + 1),
    }
    .unwrap_or(stored.len());
    stored.insert(at, track_id.to_string());
    Some(stored)
}

/// Where `video_id` belongs in `current` (which no longer holds it): after the
/// last id preceding it in `snapshot` that is still present.
fn anchored_index(current: &[String], snapshot: &[String], video_id: &str) -> usize {
    snapshot
        .iter()
        .take_while(|id| *id != video_id)
        .filter_map(|id| current.iter().position(|c| c == id))
        .max()
        .map_or(0, |i| i + 1)
}

/// Any title match outranks any channel match.
fn track_score(track: &AudioTrack, folded_query: &str) -> Option<u32> {
    let by_title = match_score(&track.title, folded_query).map(|score| score + TITLE_TIER);
    if by_title == Some(EXACT + TITLE_TIER) {
        return by_title;
    }
    by_title.max(match_score(&track.channel, folded_query))
}

const TITLE_TIER: u32 = 1000;

pub(super) fn cached_video_ids(cache_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            if path.extension().is_none_or(|ext| ext != AUDIO_EXT) {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            if !is_track_id(stem) {
                return None;
            }
            Some((stem.to_string(), path))
        })
        .collect()
}

pub(super) fn mtime_f64(meta: &std::fs::Metadata) -> Option<f64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

/// Falls back to the current time.
fn file_mtime_f64(path: &Path) -> f64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| mtime_f64(&meta))
        .unwrap_or_else(now_f64)
}

#[cfg(test)]
mod tests {
    use super::super::ids;
    use super::*;

    #[test]
    fn neighbor_track_wraps_and_falls_back() {
        let tracks = vec![
            AudioTrack::stub("aaaaaaaaaa1"),
            AudioTrack::stub("aaaaaaaaaa2"),
            AudioTrack::stub("aaaaaaaaaa3"),
        ];

        assert_eq!(
            neighbor_track(&tracks, "aaaaaaaaaa1", 1).unwrap().id,
            "aaaaaaaaaa2"
        );
        assert_eq!(
            neighbor_track(&tracks, "aaaaaaaaaa3", 1).unwrap().id,
            "aaaaaaaaaa1"
        );
        assert_eq!(
            neighbor_track(&tracks, "aaaaaaaaaa2", -1).unwrap().id,
            "aaaaaaaaaa1"
        );
        assert_eq!(
            neighbor_track(&tracks, "aaaaaaaaaa1", -1).unwrap().id,
            "aaaaaaaaaa3"
        );
        assert_eq!(
            neighbor_track(&tracks, "gone", 1).unwrap().id,
            "aaaaaaaaaa1"
        );
        assert_eq!(
            neighbor_track(&tracks, "gone", -1).unwrap().id,
            "aaaaaaaaaa3"
        );
        assert!(neighbor_track(&[], "aaaaaaaaaa1", 1).is_none());
    }

    #[test]
    fn random_track_excludes_current_unless_only_one() {
        let tracks = vec![
            AudioTrack::stub("aaaaaaaaaa1"),
            AudioTrack::stub("aaaaaaaaaa2"),
        ];
        for _ in 0..5 {
            let picked = random_track_from(tracks.clone(), "aaaaaaaaaa1").unwrap();
            assert_eq!(picked.id, "aaaaaaaaaa2");
        }
        let only = vec![AudioTrack::stub("aaaaaaaaaa1")];
        assert_eq!(
            random_track_from(only, "aaaaaaaaaa1").unwrap().id,
            "aaaaaaaaaa1"
        );
        assert!(random_track_from(Vec::new(), "aaaaaaaaaa1").is_none());
    }

    fn named(id: &str, title: &str, channel: &str) -> AudioTrack {
        AudioTrack {
            title: title.into(),
            channel: channel.into(),
            ..AudioTrack::stub(id)
        }
    }

    fn best_match<'a>(tracks: &'a [AudioTrack], query: &str) -> Option<&'a AudioTrack> {
        let folded = fold(query);
        best_scored(tracks, |track| track_score(track, &folded))
    }

    #[test]
    fn a_query_picks_the_best_titled_track() {
        let tracks = vec![
            named("aaaaaaaaaa1", "Live at the Park", "Never Gonna Records"),
            named("aaaaaaaaaa2", "Never Gonna Give You Up", "Rick Astley"),
            named("aaaaaaaaaa3", "Never Gonna Give You Up (Remix)", "Someone"),
        ];

        assert_eq!(
            best_match(&tracks, "never gonna give you up").unwrap().id,
            "aaaaaaaaaa2"
        );
        // Channel of track 1, and inside the titles of tracks 2–3
        assert_eq!(
            best_match(&tracks, "never gonna").unwrap().id,
            "aaaaaaaaaa2"
        );
        assert_eq!(
            best_match(&tracks, "rick astley").unwrap().id,
            "aaaaaaaaaa2"
        );
        assert!(best_match(&tracks, "bohemian rhapsody").is_none());
        assert!(best_match(&[], "anything").is_none());
    }

    #[test]
    fn a_restored_track_lands_after_its_surviving_predecessor() {
        let snapshot = ids(&["a", "b", "c", "d"]);
        assert_eq!(anchored_index(&ids(&["a", "b", "d"]), &snapshot, "c"), 2);
        assert_eq!(anchored_index(&ids(&["d"]), &snapshot, "a"), 0);
        assert_eq!(anchored_index(&ids(&["d"]), &snapshot, "c"), 0);
        assert_eq!(anchored_index(&ids(&["new", "a", "b"]), &snapshot, "c"), 3);
        assert_eq!(anchored_index(&ids(&["a", "b"]), &snapshot, "zz"), 2);
    }

    #[test]
    fn a_moved_track_lands_by_its_listed_neighbours() {
        // "p1" and "p2" are import placeholders: stored, never listed
        let stored = ids(&["p1", "p2", "a", "b", "c"]);
        let listed = ids(&["a", "b", "c"]);
        let moved = |id, to| move_in_library_order(stored.clone(), &listed, id, to);
        assert_eq!(moved("a", 2), Some(ids(&["p1", "p2", "b", "c", "a"])));
        assert_eq!(moved("c", 0), Some(ids(&["p1", "p2", "c", "a", "b"])));
        assert_eq!(moved("zz", 0), None);
    }

    #[test]
    fn a_move_writes_out_tracks_missing_from_the_stored_order() {
        let stored = ids(&["a", "p", "b"]);
        let listed = ids(&["a", "b", "new"]);
        assert_eq!(
            move_in_library_order(stored, &listed, "a", 1),
            Some(ids(&["p", "b", "a", "new"]))
        );
    }
}
