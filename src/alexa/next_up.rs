//! Choosing what plays next, and the token that identifies it.

use super::ReqCtx;
use crate::state::{AudioTrack, auto_token, new_token, now_f64, token_track_id};
use serde_json::Value;

/// A track chosen to play next. A queue-sourced play reuses the queue entry as
/// its token so PlaybackStarted can consume it by value.
pub(super) struct NextUp {
    pub(super) track: AudioTrack,
    pub(super) offset_ms: u64,
    pub(super) token: String,
}

impl NextUp {
    pub(super) fn at(track: AudioTrack, offset_ms: u64) -> Self {
        Self {
            token: new_token(&track.id),
            track,
            offset_ms,
        }
    }

    pub(super) fn fresh(track: AudioTrack) -> Self {
        Self::at(track, 0)
    }

    pub(super) fn from_queue(entry: String, track: AudioTrack) -> Self {
        Self {
            track,
            offset_ms: 0,
            token: entry,
        }
    }

    /// Chosen by the playback mode (see [`auto_token`]).
    pub(super) fn auto(track: AudioTrack) -> Self {
        Self {
            token: auto_token(&track.id),
            track,
            offset_ms: 0,
        }
    }
}

/// Pending command → "next up" queue → playback-mode auto-selection. A stopped
/// device only gets the pending command. `allow_live_auto` limits only the
/// auto-selection: the others are explicit choices.
pub(super) async fn queued_or_auto_next(
    ctx: &ReqCtx<'_>,
    current_token: &str,
    allow_live_auto: bool,
) -> Option<NextUp> {
    if let Some(next) = pending_next(ctx).await {
        return Some(next);
    }
    if ctx.state.is_stopped(&ctx.device_id).await {
        return None;
    }
    match queue_next(ctx, current_token).await {
        Ok(Some(next)) => return Some(next),
        Ok(None) => {}
        // Queue state unconfirmed
        Err(()) => return None,
    }

    // An upcoming stream would only fail.
    let now = now_f64();
    ctx.state
        .auto_next_track(token_track_id(current_token), |t| !t.is_upcoming(now))
        .await
        .filter(|t| allow_live_auto || !t.is_live)
        .map(NextUp::auto)
}

/// Pending → "next up" queue. `Err` if a Redis error left the queue state
/// unconfirmed. Pending is peeked: PlaybackStarted clears it.
pub(super) async fn pending_or_queue_next(
    ctx: &ReqCtx<'_>,
    current_token: &str,
) -> Result<Option<NextUp>, ()> {
    match pending_next(ctx).await {
        Some(next) => Ok(Some(next)),
        None => queue_next(ctx, current_token).await,
    }
}

async fn pending_next(ctx: &ReqCtx<'_>) -> Option<NextUp> {
    let cmd = ctx.state.peek_pending(&ctx.device_id).await?;
    (cmd.action == "play").then(|| NextUp::at(cmd.track, cmd.offset_ms))
}

async fn queue_next(ctx: &ReqCtx<'_>, current_token: &str) -> Result<Option<NextUp>, ()> {
    // The playing track's own entry is still there if PlaybackStarted failed to
    // consume it.
    while let Some((entry, track)) = ctx.state.peek_queue(&ctx.device_id).await {
        if entry == current_token {
            if !ctx.state.remove_queue_entry(&ctx.device_id, &entry).await {
                return Err(());
            }
            continue;
        }
        return Ok(Some(NextUp::from_queue(entry, track)));
    }
    Ok(None)
}

/// The request's AudioPlayer token, which survives a pause or stop, else the
/// device's current track ID.
pub(super) async fn playing_context_token(ctx: &ReqCtx<'_>, body: &Value) -> String {
    if let Some(token) = body["context"]["AudioPlayer"]["token"]
        .as_str()
        .filter(|t| !t.is_empty())
    {
        return token.to_string();
    }
    ctx.state
        .get_device(&ctx.device_id)
        .await
        .and_then(|d| d.current_track)
        .map(|t| t.id)
        .unwrap_or_default()
}
