//! The response envelope, the speech, and the AudioPlayer directives.

use super::ReqCtx;
use super::next_up::NextUp;
use crate::state::{AudioTrack, DeviceUpdate, with_start_offset};
use serde_json::{Value, json};

pub(super) fn alexa_response(response: Value) -> Value {
    json!({ "version": "1.0", "response": response })
}

pub(super) fn end_session() -> Value {
    alexa_response(json!({ "shouldEndSession": true }))
}

pub(super) fn speech(text: &str, end_session: bool) -> Value {
    alexa_response(json!({
        "outputSpeech": {
            "type": "PlainText",
            "text": text
        },
        "shouldEndSession": end_session
    }))
}

/// Alexa speaks first and starts the audio after.
pub(super) fn with_speech(mut resp: Value, text: &str) -> Value {
    resp["response"]["outputSpeech"] = json!({ "type": "PlainText", "text": text });
    resp
}

/// Empty for requests that cannot carry speech (see ReqCtx::can_speak).
pub(super) fn no_track_response(can_speak: bool, text: &str) -> Value {
    if can_speak {
        speech(text, true)
    } else {
        alexa_response(json!({}))
    }
}

pub(super) async fn stop_directive(ctx: &ReqCtx<'_>, status: &str) -> Value {
    ctx.state
        .update_device(&ctx.device_id, DeviceUpdate::new().status(status))
        .await;
    alexa_response(json!({
        "directives": [{ "type": "AudioPlayer.Stop" }],
        "shouldEndSession": true
    }))
}

/// Start `next` now, replacing whatever is playing. The device state reflects
/// it without waiting for PlaybackStarted.
pub(super) async fn play_directive(ctx: &ReqCtx<'_>, next: &NextUp) -> Value {
    ctx.state
        .update_device(
            &ctx.device_id,
            DeviceUpdate::new()
                .status("playing")
                .track(next.track.clone())
                .position(next.offset_ms),
        )
        .await;

    play_response(ctx, next, None)
}

/// A play the user asked for, which earns a fresh retry budget.
pub(super) async fn play_explicit(ctx: &ReqCtx<'_>, track: AudioTrack, offset_ms: u64) -> Value {
    ctx.state.clear_playback_failures(&ctx.device_id).await;
    play_directive(ctx, &NextUp::at(track, offset_ms)).await
}

/// ENQUEUE after `enqueue_after`, or REPLACE_ALL without it.
pub(super) fn play_response(ctx: &ReqCtx<'_>, next: &NextUp, enqueue_after: Option<&str>) -> Value {
    let NextUp {
        track,
        offset_ms,
        token,
    } = next;
    // The Echo cannot seek a relay: the URL starts there instead (see
    // `with_start_offset`).
    let (relay_start, echo_offset) = if track.streamed {
        (*offset_ms, 0)
    } else {
        (0, *offset_ms)
    };
    let token = with_start_offset(token, relay_start);
    let stream_url = format!(
        "{}{}",
        ctx.base_url,
        crate::auth::stream_path(&ctx.state.stream_secret, track, relay_start)
    );

    let mut stream = json!({
        "url": stream_url,
        "token": token,
        "offsetInMilliseconds": echo_offset
    });
    let play_behavior = if let Some(prev) = enqueue_after {
        stream["expectedPreviousToken"] = json!(prev);
        "ENQUEUE"
    } else {
        "REPLACE_ALL"
    };

    alexa_response(json!({
        "directives": [{
            "type": "AudioPlayer.Play",
            "playBehavior": play_behavior,
            "audioItem": {
                "stream": stream,
                "metadata": {
                    "title": track.title,
                    "subtitle": if track.channel.is_empty() {
                        "Echo MultiRoom".to_string()
                    } else {
                        track.channel.clone()
                    }
                }
            }
        }],
        "shouldEndSession": true
    }))
}
