//! What the AudioPlayer reports back: started, finished, stopped, nearly done,
//! or failed.

use super::ReqCtx;
use super::next_up::{NextUp, queued_or_auto_next};
use super::response::{end_session, play_directive, play_response, stop_directive};
use crate::state::{
    AudioTrack, DeviceUpdate, auto_token, is_auto_token, new_token, token_start_offset,
    token_track_id,
};
use serde_json::Value;

const MAX_PLAYBACK_RETRIES: u32 = 3;

struct AudioEvent<'a> {
    /// Also the queue entry for a queue-sourced play (see [`NextUp`]).
    token: &'a str,
    track_id: &'a str,
    offset: u64,
}

/// The position `state` reports, put on the track's timeline (see
/// `with_start_offset`).
fn track_offset(token: &str, state: &Value) -> u64 {
    let reported = state["offsetInMilliseconds"].as_u64().unwrap_or(0);
    token_start_offset(token).saturating_add(reported)
}

pub(super) async fn on_audio_event(ctx: &ReqCtx<'_>, event_type: &str, body: &Value) -> Value {
    let token = body["request"]["token"].as_str().unwrap_or("");
    let event = AudioEvent {
        token,
        track_id: token_track_id(token),
        offset: track_offset(token, &body["request"]),
    };

    match event_type {
        "AudioPlayer.PlaybackStarted" => return on_playback_started(ctx, &event).await,
        "AudioPlayer.PlaybackFinished" => {
            ctx.state.clear_playback_failures(&ctx.device_id).await;
            mark_idle(ctx).await;
        }
        "AudioPlayer.PlaybackStopped" => {
            // Also fires for external interruptions (other content starting).
            ctx.state
                .pause_if_playing(&ctx.device_id, event.track_id, event.offset)
                .await;
        }
        "AudioPlayer.PlaybackNearlyFinished" => {
            // Pending is left for PlaybackStarted to consume, so a discarded
            // ENQUEUE loses nothing.
            if let Some(next) = queued_or_auto_next(ctx, event.token, true).await {
                tracing::info!(
                    "Enqueueing next track '{}' on {}",
                    next.track.title,
                    ctx.log_id()
                );
                return play_response(ctx, &next, Some(event.token));
            }
        }
        "AudioPlayer.PlaybackFailed" => return on_playback_failed(ctx, &event, body).await,
        _ => {}
    }

    end_session()
}

/// Playback of `event.token` has begun: adopt it as the device's current track
/// and retire whatever queued it.
async fn on_playback_started(ctx: &ReqCtx<'_>, event: &AudioEvent<'_>) -> Value {
    let state = ctx.state;
    let device_id = &ctx.device_id;

    // The offset is compared too, so a newer seek that arrived between the
    // directive and the start is not taken for this one.
    let satisfies_pending = state
        .peek_pending(device_id)
        .await
        .is_some_and(|cmd| cmd.track.id == event.track_id && cmd.offset_ms == event.offset);

    // Enqueued before the device was stopped (by the sleep timer, say).
    if !satisfies_pending && state.is_stopped(device_id).await {
        tracing::info!("Stopping enqueued track on {} (stopped)", ctx.log_id());
        return stop_directive(ctx, "stopped").await;
    }
    // NearlyFinished often fires right after a track starts, so the mode may
    // have been switched off since the ENQUEUE.
    if is_auto_token(event.token) && state.playback_mode_is_off().await {
        tracing::info!(
            "Stopping auto-continued track on {} (playback mode is off)",
            ctx.log_id()
        );
        return stop_directive(ctx, "idle").await;
    }
    tracing::info!("Playback started: {}", ctx.log_id());
    let mut upd = DeviceUpdate::new().status("playing").position(event.offset);
    if let Some(track) = state.get_track(event.track_id).await {
        upd = upd.track(track);
    }
    state.update_device(device_id, upd).await;
    if satisfies_pending {
        state.clear_pending(device_id).await;
    }
    // Consumed here rather than at ENQUEUE, so a discarded directive loses no
    // track. Pending and auto tokens match no entry.
    state.remove_queue_entry(device_id, event.token).await;

    end_session()
}

/// The device could not play `event.token`: a deleted track leaves it idle, an
/// ended live stream advances like PlaybackFinished, and anything else is
/// retried before the device is marked errored.
async fn on_playback_failed(ctx: &ReqCtx<'_>, event: &AudioEvent<'_>, body: &Value) -> Value {
    let state = ctx.state;
    let device_id = &ctx.device_id;
    let err = &body["request"]["error"];
    // The failed track may be the enqueued one, with another still playing. That
    // one must be neither interrupted nor reported as stopped.
    let still_playing = playing_token(body).filter(|playing| *playing != event.token);
    let stopped = state.is_stopped(device_id).await;

    // An unplayable item must not block the tracks behind it.
    state.remove_queue_entry(device_id, event.token).await;

    // try_get_track, because a Redis error must not read as "deleted".
    let track = match state.try_get_track(event.track_id).await {
        Ok(Some(track)) => Some(track),
        Ok(None) => {
            tracing::info!(
                "Playback failed on {} for deleted track {}; leaving it idle",
                ctx.log_id(),
                event.track_id
            );
            if still_playing.is_none() {
                mark_idle(ctx).await;
            }
            return end_session();
        }
        Err(e) => {
            tracing::warn!(
                "Redis error reading track {} for a playback failure: {e}",
                event.track_id
            );
            None
        }
    };

    if let Some(track) = track.as_ref().filter(|t| t.is_live) {
        tracing::info!(
            "Live stream '{}' ended on {} ({:?})",
            track.title,
            ctx.log_id(),
            err
        );
        if still_playing.is_none() {
            mark_idle(ctx).await;
        }
        // No auto-selecting another live stream, which may have ended too. The
        // same-track exclusion keeps a pending command from retrying forever.
        if let Some(next) = queued_or_auto_next(ctx, event.token, false)
            .await
            .filter(|next| next.track.id != event.track_id)
        {
            return match still_playing {
                Some(current) => play_response(ctx, &next, Some(current)),
                None => play_directive(ctx, &next).await,
            };
        }
    } else {
        // A retry would resume a stopped device.
        if !stopped && let Some(resp) = retry_playback(ctx, body, event.token, track, err).await {
            return resp;
        }
        tracing::error!("Playback failed on {}: {:?}", ctx.log_id(), err);
        if still_playing.is_none() && !stopped {
            state
                .update_device(device_id, DeviceUpdate::new().status("error"))
                .await;
        }
    }

    end_session()
}

/// The token of the track playing right now, if any.
fn playing_token(body: &Value) -> Option<&str> {
    let playback = &body["request"]["currentPlaybackState"];
    (playback["playerActivity"] == "PLAYING")
        .then(|| playback["token"].as_str())
        .flatten()
}

/// What a finished track and an ended live stream both leave behind. "stopped"
/// is kept, for [`on_playback_started`] to stop a track already enqueued.
async fn mark_idle(ctx: &ReqCtx<'_>) {
    let mut upd = DeviceUpdate::new().position(0);
    if !ctx.state.is_stopped(&ctx.device_id).await {
        upd = upd.status("idle");
    }
    ctx.state.update_device(&ctx.device_id, upd).await;
}

/// A retry directive, or None when it is not warranted or consecutive failures
/// exceed MAX_PLAYBACK_RETRIES.
async fn retry_playback(
    ctx: &ReqCtx<'_>,
    body: &Value,
    token: &str,
    track: Option<AudioTrack>,
    err: &Value,
) -> Option<Value> {
    let track = track?;
    let cps = &body["request"]["currentPlaybackState"];
    let failed_current = cps["token"].as_str() == Some(token);

    // The REPLACE_ALL would resume playback the user had stopped.
    if !failed_current && cps["playerActivity"].as_str() != Some("PLAYING") {
        return None;
    }

    // A track that never started keeps the pending command's offset, so a web
    // seek survives and PlaybackStarted still recognizes it.
    let offset_ms = if failed_current {
        track_offset(token, cps)
    } else {
        ctx.state
            .peek_pending(&ctx.device_id)
            .await
            .filter(|cmd| cmd.action == "play" && cmd.track.id == track.id)
            .map_or(0, |cmd| cmd.offset_ms)
    };

    let failures = ctx
        .state
        .record_playback_failure(&ctx.device_id, &track.id, offset_ms)
        .await;
    if failures > MAX_PLAYBACK_RETRIES {
        return None;
    }

    tracing::warn!(
        "Playback failed on {} (attempt {failures}/{MAX_PLAYBACK_RETRIES}), \
         retrying '{}' from {offset_ms}ms: {:?}",
        ctx.log_id(),
        track.title,
        err
    );

    // Resuming a partially played track is not a new auto-continuation, so the
    // marker is dropped once playback has progressed.
    let retry = NextUp {
        token: if is_auto_token(token) && offset_ms == 0 {
            auto_token(&track.id)
        } else {
            new_token(&track.id)
        },
        track,
        offset_ms,
    };

    // The track still playing is not interrupted.
    if !failed_current {
        let current = cps["token"].as_str()?;
        return Some(play_response(ctx, &retry, Some(current)));
    }
    Some(play_directive(ctx, &retry).await)
}
