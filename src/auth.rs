use crate::state::{AppState, AudioTrack};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

/// Generous, since one URL serves the Range requests of a whole long track.
const STREAM_URL_TTL_SECS: u64 = 24 * 3600;

/// The one path that accepts `?token=`. Must match useWebSocket() in
/// front/src/hooks.ts.
pub const WS_PATH: &str = "/ws";

pub async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();

    // Verified by Amazon's signature instead.
    if path == "/alexa" {
        return next.run(request).await;
    }

    // Echo devices cannot send headers, so audio URLs carry a signature, which
    // is required even without an API_TOKEN.
    if let Some(audio_id) = audio_endpoint_id(path) {
        let ok = verify_stream_query(&state.stream_secret, audio_id, request.uri().query())
            || state
                .api_token
                .as_deref()
                .is_some_and(|expected| bearer_token_eq(&request, expected));
        return if ok {
            next.run(request).await
        } else {
            unauthorized()
        };
    }

    let Some(ref expected) = state.api_token else {
        // Without a token, any page the user visits could drive the API.
        return if is_cross_origin(request.headers()) {
            crate::handlers::AppError::forbidden("Cross-origin request").into_response()
        } else {
            next.run(request).await
        };
    };

    if bearer_token_eq(&request, expected)
        || verify_query_token(expected, path, request.uri().query())
    {
        next.run(request).await
    } else {
        unauthorized()
    }
}

fn unauthorized() -> Response {
    crate::handlers::AppError::unauthorized().into_response()
}

/// Whether a browser sent this from a page of another host. CORS does not cover
/// WebSockets or simple POSTs. Clients other than browsers send no Origin.
fn is_cross_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return false;
    };
    let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://"));
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    match (origin_host, host) {
        (Some((_, origin_host)), Some(host)) => !origin_host.eq_ignore_ascii_case(host),
        _ => true,
    }
}

fn bearer_token_eq(request: &Request, expected: &str) -> bool {
    request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|token| constant_time_eq(token, expected))
}

/// A fresh hex-encoded 256-bit key. `None` if the OS entropy source fails.
pub fn random_secret() -> Option<String> {
    let mut bytes = [0u8; 32];
    openssl::rand::rand_bytes(&mut bytes).ok()?;
    Some(hex(&bytes))
}

/// "exp=...&sig=..." for stream URLs.
fn stream_query(secret: &str, audio_id: &str) -> String {
    // An unreadable clock yields an already-expired URL.
    let exp = now_secs().map_or(0, |now| now + STREAM_URL_TTL_SECS);
    let sig = sign(secret, audio_id, exp);
    format!("exp={exp}&sig={sig}")
}

/// A track's signed stream path, `secret` being [`AppState::stream_secret`].
/// `start_ms` (read by /relay only) is unsigned: it grants nothing extra.
pub fn stream_path(secret: &str, track: &AudioTrack, start_ms: u64) -> String {
    let audio_id = &track.id;
    let endpoint = if track.is_live {
        "live"
    } else if track.streamed {
        "relay"
    } else {
        "stream"
    };
    let query = stream_query(secret, audio_id);
    let start = if start_ms > 0 {
        format!("&start={start_ms}")
    } else {
        String::new()
    };
    format!("/api/audio/{audio_id}/{endpoint}?{query}{start}")
}

/// Whether `?token=` authenticates this request. Only the WebSocket handshake
/// qualifies, as browsers cannot attach headers to it; elsewhere the token
/// would leak into logs and history.
fn verify_query_token(expected: &str, path: &str, query: Option<&str>) -> bool {
    path == WS_PATH
        && query_param(query, "token").is_some_and(|token| constant_time_eq(&token, expected))
}

fn verify_stream_query(secret: &str, audio_id: &str, query: Option<&str>) -> bool {
    let Some(exp) = query_param(query, "exp").and_then(|v| v.parse::<u64>().ok()) else {
        return false;
    };
    let Some(sig) = query_param(query, "sig") else {
        return false;
    };
    // An unreadable clock fails closed.
    now_secs().is_some_and(|now| exp >= now) && constant_time_eq(&sign(secret, audio_id, exp), &sig)
}

fn sign(secret: &str, audio_id: &str, exp: u64) -> String {
    #[expect(
        clippy::expect_used,
        reason = "Hmac::new_from_slice accepts a key of any length"
    )]
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(audio_id.as_bytes());
    mac.update(b"\n");
    mac.update(exp.to_string().as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// The track ID in an audio path. Must match the routes in main.rs and
/// [`stream_path`].
fn audio_endpoint_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/api/audio/")?;
    rest.strip_suffix("/stream")
        .or_else(|| rest.strip_suffix("/live"))
        .or_else(|| rest.strip_suffix("/relay"))
}

/// A percent-decoded query parameter.
fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<Cow<'a, str>> {
    url::form_urlencoded::parse(query?.as_bytes()).find_map(|(k, v)| (k == key).then_some(v))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && openssl::memcmp::eq(a.as_bytes(), b.as_bytes())
}

/// `None` if the clock predates 1970.
fn now_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_pads_every_byte_to_two_digits() {
        assert_eq!(hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(hex(&[]), "");
        assert_eq!(sign("secret", "abc123", 0).len(), 64);
    }

    #[test]
    fn a_signed_stream_query_verifies_only_as_issued() {
        let q = stream_query("secret", "abc123");
        assert!(verify_stream_query("secret", "abc123", Some(&q)));
        assert!(!verify_stream_query("secret", "other", Some(&q)));
        assert!(!verify_stream_query("wrong", "abc123", Some(&q)));
        assert!(!verify_stream_query("secret", "abc123", None));
        assert!(!verify_stream_query("secret", "abc123", Some("exp=123")));
        assert!(!verify_stream_query(
            "secret",
            "abc123",
            Some("sig=deadbeef")
        ));
    }

    #[test]
    fn rejects_expired_or_tampered_exp() {
        let now = now_secs().expect("test host clock is after 1970");
        let exp = now - 1;
        let q = format!("exp={exp}&sig={}", sign("secret", "abc123", exp));
        assert!(!verify_stream_query("secret", "abc123", Some(&q)));

        let future = now + 100;
        let q = format!("exp={future}&sig={}", sign("secret", "abc123", exp));
        assert!(!verify_stream_query("secret", "abc123", Some(&q)));
    }

    #[test]
    fn stream_path_is_always_signed() {
        for secret in ["secret", &random_secret().expect("entropy is available")] {
            for (is_live, streamed, endpoint) in [
                (false, false, "stream"),
                (true, false, "live"),
                (false, true, "relay"),
            ] {
                let track = AudioTrack {
                    is_live,
                    streamed,
                    ..AudioTrack::from_meta("abc123", &serde_json::Value::Null, 0.0, String::new())
                };
                let path = stream_path(secret, &track, 0);
                let (base, query) = path.split_once('?').expect("signed path has a query");
                assert_eq!(base, format!("/api/audio/abc123/{endpoint}"));
                assert!(verify_stream_query(secret, "abc123", Some(query)));
            }
        }
    }

    #[test]
    fn audio_endpoint_id_handles_stream_and_live() {
        assert_eq!(
            audio_endpoint_id("/api/audio/abc123/stream"),
            Some("abc123")
        );
        assert_eq!(audio_endpoint_id("/api/audio/abc123/live"), Some("abc123"));
        assert_eq!(audio_endpoint_id("/api/audio/abc123/relay"), Some("abc123"));
        assert_eq!(audio_endpoint_id("/api/audio/abc123/other"), None);
        assert_eq!(audio_endpoint_id("/api/tracks"), None);
    }

    #[test]
    fn query_token_is_accepted_only_on_the_ws_path() {
        let q = Some("token=secret");
        assert!(verify_query_token("secret", "/ws", q));
        assert!(!verify_query_token("secret", "/api/tracks", q));
        assert!(!verify_query_token("secret", "/api/play", q));
        assert!(!verify_query_token("secret", "/ws/", q));
        assert!(!verify_query_token("secret", "/ws", Some("token=wrong")));
        assert!(!verify_query_token("secret", "/ws", None));
    }

    #[test]
    fn only_a_page_of_another_host_is_cross_origin() {
        let cross = |origin: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "localhost:8888".parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            is_cross_origin(&headers)
        };
        assert!(!cross(None));
        assert!(!cross(Some("http://localhost:8888")));
        assert!(cross(Some("https://evil.example")));
        assert!(cross(Some("http://localhost:3000")));
        assert!(cross(Some("null")));
    }

    #[test]
    fn query_param_decodes_percent_encoding() {
        assert_eq!(
            query_param(Some("token=a%2Bb%20c"), "token").as_deref(),
            Some("a+b c")
        );
        assert_eq!(
            query_param(Some("token=plain"), "token").as_deref(),
            Some("plain")
        );
        assert_eq!(query_param(Some("token=x"), "other"), None);
    }
}
