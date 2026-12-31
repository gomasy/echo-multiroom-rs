//! Serving audio: the cached file, the CDN relays, and their signed URLs.

use super::{AppError, AppResult, track_or_404};
use crate::state::{AUDIO_MIME, AppState, RelaySource, live_source, spawn_reader, stderr_snippet};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::SeekFrom;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

/// Each read is a blocking-pool hop, too many at ReaderStream's 4 KiB default.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

const RELAY_REQUEST_BYTES: &str = "1048576";

/// GET /api/audio/:id/stream (Range supported)
pub async fn stream_audio(
    State(state): State<Arc<AppState>>,
    Path(audio_id): Path<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let track = track_or_404(&state, &audio_id).await?;

    let mut file = fs::File::open(&track.file_path)
        .await
        .map_err(|e| AppError::not_found(format!("Failed to open file: {e}")))?;
    let total = file
        .metadata()
        .await
        .map_err(|e| AppError::internal(format!("Failed to stat file: {e}")))?
        .len() as usize;

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map_or(ByteRange::Ignored, |r| parse_byte_range(r, total));

    if matches!(range, ByteRange::Unsatisfiable) {
        return Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [
                (header::CONTENT_RANGE, format!("bytes */{total}")),
                (header::ACCEPT_RANGES, "bytes".to_string()),
            ],
        )
            .into_response());
    }

    let mut resp = Response::builder()
        .header(header::CONTENT_TYPE, AUDIO_MIME)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, max-age=3600");

    let body = if let ByteRange::Satisfiable { start, end } = range {
        file.seek(SeekFrom::Start(start as u64))
            .await
            .map_err(|e| AppError::internal(format!("Failed to seek: {e}")))?;
        let len = end - start + 1;
        resp = resp
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            )
            .header(header::CONTENT_LENGTH, len);
        Body::from_stream(ReaderStream::with_capacity(
            file.take(len as u64),
            STREAM_CHUNK_BYTES,
        ))
    } else {
        resp = resp.header(header::CONTENT_LENGTH, total);
        Body::from_stream(ReaderStream::with_capacity(file, STREAM_CHUNK_BYTES))
    };

    resp.body(body)
        .map_err(|e| AppError::internal(format!("Failed to build response: {e}")))
}

/// GET /api/audio/:id/live
pub async fn live_audio(
    State(state): State<Arc<AppState>>,
    Path(audio_id): Path<String>,
) -> AppResult<Response> {
    let track = track_or_404(&state, &audio_id).await?;
    if !track.is_live {
        return Err(AppError::bad_request("Track is not a live stream"));
    }
    let source = live_source(&audio_id).await.map_err(AppError::internal)?;
    relay_as_adts(&source, None, None)
}

#[derive(Deserialize)]
pub struct RelayQuery {
    /// Milliseconds into the track.
    #[serde(default)]
    start: u64,
}

/// GET /api/audio/:id/relay
///
/// The client cannot seek a relay, so `start` is applied here.
pub async fn relay_audio(
    State(state): State<Arc<AppState>>,
    Path(audio_id): Path<String>,
    Query(query): Query<RelayQuery>,
) -> AppResult<Response> {
    let track = track_or_404(&state, &audio_id).await?;
    if !track.streamed {
        return Err(AppError::bad_request("Track is not a streamed track"));
    }

    let start_ms = track.clamp_offset_ms(query.start);
    let remaining =
        Duration::from_millis(track.duration.saturating_mul(1000).saturating_sub(start_ms));
    let source = state
        .relay_source(&audio_id, remaining)
        .await
        .map_err(AppError::internal)?;

    let forget = ForgetOnFailure {
        state: state.clone(),
        video_id: audio_id,
        url: source.url.clone(),
    };
    relay_as_adts(&source, Some(start_ms), Some(forget))
}

/// Drops the kept relay source if ffmpeg fails, so the retry resolves afresh.
struct ForgetOnFailure {
    state: Arc<AppState>,
    video_id: String,
    url: String,
}

/// Stream `source` through ffmpeg as ADTS AAC, which an Echo can play where it
/// cannot play muxed HLS or a remote DASH container.
///
/// `start_ms` is set for a finite source. It reconnects, as the CDN may drop a
/// connection ffmpeg reads only as fast as the Echo drains.
fn relay_as_adts(
    source: &RelaySource,
    start_ms: Option<u64>,
    forget_on_failure: Option<ForgetOnFailure>,
) -> AppResult<Response> {
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-loglevel", "error"]);
    if let Some(start_ms) = start_ms {
        cmd.args(["-reconnect", "1", "-reconnect_on_network_error", "1"])
            .args(["-reconnect_delay_max", "5"]);
        if start_ms > 0 {
            cmd.arg("-ss").arg(format!("{start_ms}ms"));
        }
    }
    if !source.headers.is_empty() {
        cmd.arg("-headers").arg(&source.headers);
    }
    if source.bounded_ranges {
        cmd.args(["-initial_request_size", RELAY_REQUEST_BYTES])
            .args(["-request_size", RELAY_REQUEST_BYTES]);
    }
    if !source.cookies.is_empty() {
        cmd.arg("-cookies").arg(&source.cookies);
    }
    // ADTS carries only AAC, and muxed HLS often reports "unknown".
    let acodec = &source.acodec;
    let codec_args: &[&str] = if acodec.starts_with("mp4a") || acodec.starts_with("aac") {
        &["-c:a", "copy"]
    } else {
        tracing::info!("Relayed audio codec '{acodec}' is not AAC, transcoding");
        &["-c:a", "aac", "-b:a", "128k"]
    };
    let mut child = cmd
        .arg("-i")
        .arg(&source.url)
        .arg("-vn")
        .args(codec_args)
        .args(["-f", "adts", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AppError::internal(format!("Failed to run ffmpeg: {e}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::internal("Failed to capture ffmpeg stdout"))?;
    let stderr = child.stderr.take().map(spawn_reader);

    // The client leaving closes the pipe and ffmpeg exits via EPIPE.
    tokio::spawn(async move {
        let status = child.wait().await;
        let err = stderr_snippet(stderr).await;
        match status {
            Ok(status) if err.is_empty() => tracing::info!("ffmpeg exited: {status}"),
            Ok(status) => tracing::warn!("ffmpeg exited: {status}: {err}"),
            Err(e) => tracing::warn!("ffmpeg wait error: {e}"),
        }
        if !err.is_empty()
            && !err.contains("Broken pipe")
            && let Some(f) = forget_on_failure
        {
            f.state.forget_relay_source(&f.video_id, &f.url).await;
        }
    });

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/aac".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Body::from_stream(ReaderStream::new(stdout)),
    )
        .into_response())
}

/// GET /api/audio/:id/url
///
/// A signed stream URL for the browser preview player.
pub async fn audio_url(
    State(state): State<Arc<AppState>>,
    Path(audio_id): Path<String>,
) -> AppResult<Json<Value>> {
    let track = track_or_404(&state, &audio_id).await?;
    let url = crate::auth::stream_path(&state.stream_secret, &track, 0);
    Ok(Json(json!({ "url": url })))
}

#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// Inclusive; served as a 206.
    Satisfiable { start: usize, end: usize },
    /// Names no byte the file has: a 416 (RFC 9110 §15.5.17).
    Unsatisfiable,
    /// Unparsable or multi-range: the whole file as a 200 (RFC 9110 §14.2).
    Ignored,
}

fn parse_byte_range(header: &str, total: usize) -> ByteRange {
    let Some(spec) = header.strip_prefix("bytes=") else {
        return ByteRange::Ignored;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Ignored;
    };

    if first.is_empty() {
        // Suffix range: the last N bytes.
        let Ok(suffix_len) = last.parse::<usize>() else {
            return ByteRange::Ignored;
        };
        if suffix_len == 0 || total == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Satisfiable {
            start: total.saturating_sub(suffix_len),
            end: total - 1,
        };
    }

    let Ok(start) = first.parse::<usize>() else {
        return ByteRange::Ignored;
    };
    let end = if last.is_empty() {
        total.saturating_sub(1)
    } else {
        let Ok(end) = last.parse::<usize>() else {
            return ByteRange::Ignored;
        };
        // Invalid rather than unsatisfiable.
        if end < start {
            return ByteRange::Ignored;
        }
        end.min(total.saturating_sub(1))
    };
    if start >= total {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Satisfiable { start, end }
}

#[cfg(test)]
mod tests {
    use super::{ByteRange, parse_byte_range};

    fn served(start: usize, end: usize) -> ByteRange {
        ByteRange::Satisfiable { start, end }
    }

    #[test]
    fn parses_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), served(0, 99));
        assert_eq!(parse_byte_range("bytes=900-1999", 1000), served(900, 999));
        assert_eq!(parse_byte_range("bytes=500-", 1000), served(500, 999));
        assert_eq!(parse_byte_range("bytes=-100", 1000), served(900, 999));
        assert_eq!(parse_byte_range("bytes=-2000", 1000), served(0, 999));
    }

    #[test]
    fn ranges_outside_the_file_are_unsatisfiable() {
        assert_eq!(
            parse_byte_range("bytes=1000-", 1000),
            ByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=1000-1005", 1000),
            ByteRange::Unsatisfiable
        );
        assert_eq!(parse_byte_range("bytes=-0", 1000), ByteRange::Unsatisfiable);
        assert_eq!(parse_byte_range("bytes=0-99", 0), ByteRange::Unsatisfiable);
        assert_eq!(parse_byte_range("bytes=0-", 0), ByteRange::Unsatisfiable);
        assert_eq!(parse_byte_range("bytes=-10", 0), ByteRange::Unsatisfiable);
    }

    #[test]
    fn unparsable_ranges_are_ignored() {
        assert_eq!(parse_byte_range("bytes=5-2", 1000), ByteRange::Ignored);
        assert_eq!(parse_byte_range("items=0-99", 1000), ByteRange::Ignored);
        assert_eq!(parse_byte_range("bytes=abc-", 1000), ByteRange::Ignored);
        assert_eq!(parse_byte_range("bytes=0-abc", 1000), ByteRange::Ignored);
        assert_eq!(parse_byte_range("bytes=100", 1000), ByteRange::Ignored);
        assert_eq!(parse_byte_range("bytes=0-1,5-6", 1000), ByteRange::Ignored);
    }
}
