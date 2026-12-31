//! Opening the skill, and picking playback back up.

use super::ReqCtx;
use super::next_up::NextUp;
use super::response::{no_track_response, play_directive, play_explicit, speech};
use crate::state::DeviceUpdate;
use rust_i18n::t;
use serde_json::Value;

pub(super) async fn on_launch(ctx: &ReqCtx<'_>) -> Value {
    if let Some(resp) = start_or_resume(ctx).await {
        return resp;
    }

    ctx.state
        .update_device(&ctx.device_id, DeviceUpdate::new().status("idle"))
        .await;

    speech(&t!("alexa_connected", locale = &ctx.locale), false)
}

/// A pending web command, the head of the Up Next queue, or the track the
/// launch interrupted. LaunchRequest and PlayFromWebIntent share this because
/// Alexa routes skill-opening phrases to either.
pub(super) async fn start_or_resume(ctx: &ReqCtx<'_>) -> Option<Value> {
    if let Some(resp) = start_pending_or_queue(ctx).await {
        return Some(resp);
    }

    // A finished track is remembered but not replayed.
    let dev = ctx.state.get_device(&ctx.device_id).await?;
    if !dev.playback_in_progress() {
        return None;
    }
    Some(play_explicit(ctx, dev.current_track?, dev.position_ms).await)
}

/// Unlike [`super::next_up::pending_or_queue_next`], this consumes pending, and
/// leaves the queue alone while a track is in progress (a seek reload would
/// discard one).
async fn start_pending_or_queue(ctx: &ReqCtx<'_>) -> Option<Value> {
    if let Some(cmd) = ctx.state.take_pending(&ctx.device_id).await
        && cmd.action == "play"
    {
        tracing::info!("Auto-playing queued track on {}", ctx.log_id());
        let next = NextUp::at(cmd.track, cmd.offset_ms);
        return Some(play_directive(ctx, &next).await);
    }

    let in_progress = ctx
        .state
        .get_device(&ctx.device_id)
        .await
        .is_some_and(|d| d.playback_in_progress());
    if !in_progress && let Some((entry, track)) = ctx.state.peek_queue(&ctx.device_id).await {
        tracing::info!("Starting next-up track on {}", ctx.log_id());
        return Some(play_directive(ctx, &NextUp::from_queue(entry, track)).await);
    }
    None
}

pub(super) async fn resume_playback(ctx: &ReqCtx<'_>) -> Value {
    if let Some(resp) = start_pending_or_queue(ctx).await {
        return resp;
    }
    if let Some(dev) = ctx.state.get_device(&ctx.device_id).await
        && let Some(track) = dev.current_track
    {
        return play_explicit(ctx, track, dev.position_ms).await;
    }
    no_track_response(ctx.can_speak, &t!("alexa_no_track", locale = &ctx.locale))
}
