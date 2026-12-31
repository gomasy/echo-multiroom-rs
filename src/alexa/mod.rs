//! The Alexa skill: what an Echo asks of us, and the directives it gets back.
//!
//! - [`verify`] — proving a request came from Amazon, for this skill
//! - [`session`] — opening the skill, and picking playback back up
//! - [`intent`] — spoken commands, touch and remote controls
//! - [`event`] — what the AudioPlayer reports back
//! - [`next_up`] — choosing what plays next, and the token identifying it
//! - [`response`] — the envelope, the speech, and the AudioPlayer directives

mod event;
mod intent;
mod next_up;
mod response;
mod session;
mod verify;

pub use verify::{skill_id, verify_application_id, verify_request, verify_timestamp};

use crate::state::AppState;
use response::{alexa_response, no_track_response};
use rust_i18n::t;
use serde_json::{Value, json};
use std::sync::Arc;

/// Everything derived once from a request and needed throughout the response.
struct ReqCtx<'a> {
    state: &'a Arc<AppState>,
    device_id: String,
    base_url: &'a str,
    locale: String,
    /// AudioPlayer and PlaybackController responses may not carry speech.
    can_speak: bool,
}

impl ReqCtx<'_> {
    /// Short device suffix for log lines.
    fn log_id(&self) -> &str {
        tail_chars(&self.device_id, 8)
    }
}

pub async fn handle_alexa(state: &Arc<AppState>, body: Value, base_url: &str) -> Value {
    let req_type = body["request"]["type"].as_str().unwrap_or("");

    // Alexa discards the response. Returning before registration keeps a
    // session teardown from resurrecting a device just deleted.
    if req_type == "SessionEndedRequest" {
        return alexa_response(json!({}));
    }

    let locale = crate::locale::or_default(body["request"]["locale"].as_str());
    let can_speak = matches!(req_type, "LaunchRequest" | "IntentRequest");

    // A placeholder would be a phantom device for /api/play-all to target.
    let Some(device_id) = body["context"]["System"]["device"]["deviceId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        tracing::warn!("Rejecting Alexa {req_type} with no deviceId");
        return no_track_response(can_speak, &t!("alexa_not_understood", locale = &locale));
    };

    let ctx = ReqCtx {
        state,
        device_id,
        base_url,
        locale,
        can_speak,
    };

    let name = format!("Echo-{}", tail_chars(&ctx.device_id, 6));
    state.register_device(&ctx.device_id, &name).await;

    let resp = match req_type {
        "LaunchRequest" => session::on_launch(&ctx).await,
        "IntentRequest" => intent::on_intent(&ctx, &body).await,
        t if t.starts_with("AudioPlayer.") => event::on_audio_event(&ctx, t, &body).await,
        t if t.starts_with("PlaybackController.") => {
            intent::on_playback_controller(&ctx, t, &body).await
        }
        _ => no_track_response(
            ctx.can_speak,
            &t!("alexa_not_understood", locale = &ctx.locale),
        ),
    };

    state.broadcast_devices().await;
    resp
}

fn tail_chars(s: &str, n: usize) -> &str {
    let skip = s.chars().count().saturating_sub(n);
    let offset = s.char_indices().nth(skip).map_or(s.len(), |(i, _)| i);
    &s[offset..]
}
