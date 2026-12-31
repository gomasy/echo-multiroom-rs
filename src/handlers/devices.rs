//! Device state and playback control. The skill cannot push directives, so
//! every command waits in Redis for the device's next contact (see
//! crate::alexa).

use super::{AppError, AppResult, client_locale, device_or_404, track_or_404, written_or_err};
use crate::state::{
    AppState, AudioTrack, DeviceState, DeviceUpdate, PlayAllRequest, PlayRequest, SeekRequest,
    SyncRequest, WriteOutcome,
};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Json;
use rust_i18n::t;
use serde_json::{Value, json};
use std::sync::Arc;

/// GET /api/devices
pub async fn get_devices(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.devices_json().await)
}

/// POST /api/play
pub async fn play_on_devices(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PlayRequest>,
) -> AppResult<Json<Value>> {
    let track = track_or_404(&state, &req.track_id).await?;
    let locale = client_locale(&headers);
    queue_on_devices(&state, track, req.device_ids, &locale).await
}

/// POST /api/play-all
pub async fn play_on_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PlayAllRequest>,
) -> AppResult<Json<Value>> {
    let track = track_or_404(&state, &req.track_id).await?;
    let locale = client_locale(&headers);
    let device_ids = all_device_ids(&state).await?;
    queue_on_devices(&state, track, device_ids, &locale).await
}

async fn all_device_ids(state: &AppState) -> AppResult<Vec<String>> {
    state
        .device_ids()
        .await
        .map_err(|e| AppError::internal(format!("Failed to list devices: {e}")))
}

/// Apply a write to every device, returning those it reached. Unregistered ones
/// are skipped; reaching none is an error. The ID is handed over owned for the
/// reason `VideoJob::run` documents.
async fn reach_devices<F, Fut>(
    device_ids: Vec<String>,
    failed: &'static str,
    write: F,
) -> AppResult<Vec<String>>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = WriteOutcome>,
{
    let mut reached = Vec::new();
    let mut write_failed = false;
    for did in device_ids {
        match write(did.clone()).await {
            WriteOutcome::Written => reached.push(did),
            WriteOutcome::Gone => {}
            WriteOutcome::Failed => write_failed = true,
        }
    }
    if reached.is_empty() {
        return Err(if write_failed {
            AppError::internal(failed)
        } else {
            AppError::bad_request("No valid devices")
        });
    }
    Ok(reached)
}

async fn queue_on_devices(
    state: &AppState,
    track: AudioTrack,
    device_ids: Vec<String>,
    locale: &str,
) -> AppResult<Json<Value>> {
    let queued = reach_devices(device_ids, "Failed to queue playback", |did| {
        let track = track.clone();
        async move { state.queue_play(&did, track, 0).await }
    })
    .await?;

    state.broadcast_devices().await;

    Ok(Json(json!({
        "status": "queued",
        "devices": queued,
        "message": t!("api_play_queued", locale = locale),
    })))
}

/// POST /api/queue
pub async fn queue_next(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PlayRequest>,
) -> AppResult<Json<Value>> {
    let locale = client_locale(&headers);
    let track = track_or_404(&state, &req.track_id).await?;
    let (state, track) = (&state, &track);
    let queued = reach_devices(req.device_ids, "Failed to queue track", |did| async move {
        state.push_queue(&did, &track.id).await
    })
    .await?;
    state.broadcast_devices().await;

    Ok(Json(json!({
        "status": "ok",
        "devices": queued,
        "message": t!("api_queued_next", locale = &locale, title = &track.title),
    })))
}

/// DELETE /api/devices/:id/queue/:entry
pub async fn remove_queue_item(
    State(state): State<Arc<AppState>>,
    Path((device_id, entry)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    let removed = state.remove_queue_entry(&device_id, &entry).await;
    // Broadcast even on a miss: the client's view may be the stale one
    state.broadcast_devices().await;
    if !removed {
        return Err(AppError::not_found("Queue item not found"));
    }
    Ok(Json(json!({ "status": "ok" })))
}

/// DELETE /api/devices/:id/queue
pub async fn clear_queue(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
) -> AppResult<Json<Value>> {
    // DEL cannot tell "no device" from "empty queue".
    if !state.device_exists(&device_id).await {
        return Err(AppError::not_found("Device not found"));
    }
    state.clear_queue(&device_id).await;
    state.broadcast_devices().await;
    Ok(Json(json!({ "status": "ok" })))
}

/// DELETE /api/devices/:id/pending
pub async fn cancel_pending(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
) -> AppResult<Json<Value>> {
    let cancelled = state.cancel_pending(&device_id).await;
    // Broadcast even on a miss: the client's view may be the stale one
    state.broadcast_devices().await;
    if !cancelled {
        return Err(AppError::not_found("Nothing queued for this device"));
    }
    Ok(Json(json!({ "status": "ok" })))
}

/// POST /api/devices/:id/seek
pub async fn seek_device(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
    Json(req): Json<SeekRequest>,
) -> AppResult<Json<Value>> {
    let dev = device_or_404(&state, &device_id).await?;
    let track = dev
        .current_track
        .ok_or_else(|| AppError::bad_request("Device has no track to seek"))?;
    if track.is_live {
        return Err(AppError::bad_request("Cannot seek a live stream"));
    }
    let max_ms = track
        .max_offset_ms()
        .ok_or_else(|| AppError::bad_request("Track duration is unknown"))?;
    let position_ms = req.position_ms.min(max_ms);
    written_or_err(
        state.queue_play(&device_id, track, position_ms).await,
        "Device not found",
        "Failed to queue seek",
    )?;
    state.broadcast_devices().await;

    Ok(Json(json!({
        "status": "queued",
        "position_ms": position_ms,
    })))
}

/// POST /api/devices/:id/sync
///
/// Queue this device's current track on the others at its position.
pub async fn sync_devices(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SyncRequest>,
) -> AppResult<Json<Value>> {
    let leader = device_or_404(&state, &device_id).await?;
    let track = leader
        .current_track
        .clone()
        .ok_or_else(|| AppError::bad_request("Device has no track to sync"))?;
    let position_ms = sync_offset(&leader, &track);

    let followers = match req.device_ids {
        Some(ids) => ids,
        None => all_device_ids(&state).await?,
    };
    let followers: Vec<String> = followers
        .into_iter()
        .filter(|id| *id != device_id)
        .collect();
    if followers.is_empty() {
        return Err(AppError::bad_request("No other devices to sync"));
    }

    let (state, track) = (&state, &track);
    let synced = reach_devices(followers, "Failed to queue playback", |did| async move {
        state.queue_play(&did, track.clone(), position_ms).await
    })
    .await?;
    state.broadcast_devices().await;

    Ok(Json(json!({
        "status": "queued",
        "devices": synced,
        "position_ms": position_ms,
        "message": t!("api_sync_queued", locale = &client_locale(&headers)),
    })))
}

/// The leader's position clamped short of the end, or zero for a live stream.
fn sync_offset(leader: &DeviceState, track: &AudioTrack) -> u64 {
    if track.is_live {
        return 0;
    }
    track.clamp_offset_ms(leader.estimated_position_ms(crate::state::now_f64()))
}

/// POST /api/devices/:id/stop
pub async fn stop_device(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
) -> AppResult<Json<Value>> {
    // update_device already reads the device, so it reports the 404 rather than
    // us paying for a second lookup
    if !state
        .update_device(&device_id, DeviceUpdate::new().status("stopped"))
        .await
    {
        return Err(AppError::not_found("Device not found"));
    }
    state.broadcast_devices().await;
    Ok(Json(json!({ "status": "ok" })))
}

/// DELETE /api/devices/:id
pub async fn delete_device(
    State(state): State<Arc<AppState>>,
    Path(device_id): Path<String>,
) -> AppResult<Json<Value>> {
    state
        .remove_device(&device_id)
        .await
        .ok_or_else(|| AppError::not_found("Device not found"))?;
    state.broadcast_devices().await;
    Ok(Json(json!({ "status": "ok" })))
}
