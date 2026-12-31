//! The WebSocket push channel: a snapshot on connect, broadcasts after, and the
//! commands a client can send back.

use crate::state::{
    AppState, DownloadError, FetchMode, UrlKind, classify_url, tracks_update_message,
};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::Response;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedSender;

/// WS /ws
pub async fn ws_upgrade(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| ws_handler(socket, state))
}

/// The state a client mirrors, except the track list, which is paged over REST.
async fn init_message(state: &AppState) -> String {
    let (devices, playback_mode, downloads, playlists, active_playlist, sleep_timer) = tokio::join!(
        state.devices_json(),
        state.playback_mode(),
        state.downloads_json(),
        state.playlists_json(),
        state.active_playlist(),
        state.sleep_timer(),
    );
    json!({
        "type": "init",
        "version": crate::VERSION,
        "devices": devices,
        "playback_mode": playback_mode,
        "downloads": downloads,
        "playlists": playlists,
        "active_playlist": active_playlist,
        "sleep_timer": sleep_timer,
        "tracks_rev": state.tracks_rev(),
    })
    .to_string()
}

async fn ws_handler(mut socket: WebSocket, state: Arc<AppState>) {
    // Subscribed before the snapshot is built, so no update falls in between.
    let mut rx = state.tx.subscribe();

    if socket
        .send(Message::Text(init_message(&state).await.into()))
        .await
        .is_err()
    {
        return;
    }

    // Responses to this client only
    let (client_tx, mut client_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    loop {
        tokio::select! {
            broadcast = rx.recv() => {
                // Matched exhaustively: select! disables a branch whose pattern
                // fails, so one Lagged would stall later broadcasts.
                match broadcast {
                    Ok(msg) => {
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    // The skipped messages are gone, so everything is sent
                    // again.
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("WebSocket client lagged by {n} message(s); resyncing");
                        let init = init_message(&state).await;
                        let tracks = tracks_update_message().to_string();
                        if socket.send(Message::Text(init.into())).await.is_err()
                            || socket.send(Message::Text(tracks.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }

            Some(msg) = client_rx.recv() => {
                if socket.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }

            recv = socket.recv() => {
                match recv {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(data) = serde_json::from_str::<Value>(&text) {
                            handle_ws_message(&state, &client_tx, &data).await;
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }

            else => break,
        }
    }
}

async fn handle_ws_message(
    state: &Arc<AppState>,
    client_tx: &UnboundedSender<String>,
    data: &Value,
) {
    match data["type"].as_str().unwrap_or("") {
        "ping" => {
            let _ = client_tx.send(json!({ "type": "pong" }).to_string());
        }
        "extract_audio" => {
            // Absent means a download.
            let mode = FetchMode::new(data["stream"].as_bool().unwrap_or(false));
            start_extract(state, client_tx, data["url"].as_str(), mode).await;
        }
        "set_playback_mode" => {
            if let Some(mode) = data["mode"].as_str()
                && state.set_playback_mode(mode).await
            {
                state.broadcast_playback_mode(mode);
            }
        }
        "set_active_playlist" => {
            // null means the full library
            let playlist = data["playlist"].as_str();
            if state.set_active_playlist(playlist).await {
                state.broadcast_active_playlist().await;
            }
        }
        "cancel_downloads" => {
            state.cancel_downloads().await;
        }
        "set_sleep_timer" => {
            let requested = &data["minutes"];
            // Absent and null both mean "no timer"; an unusable value is
            // ignored.
            let minutes = if requested.is_null() {
                Some(0)
            } else {
                requested.as_u64()
            };
            match minutes {
                Some(0) => state.cancel_sleep_timer().await,
                Some(minutes) => {
                    // A rejected value leaves a running timer alone
                    if state.set_sleep_timer(minutes).await.is_none() {
                        return;
                    }
                }
                None => {
                    tracing::warn!("Ignoring set_sleep_timer with unusable minutes: {requested}");
                    return;
                }
            }
            state.broadcast_sleep_timer().await;
        }
        _ => {}
    }
}

/// Fetch the URL on its own task, reporting the outcome over client_tx.
async fn start_extract(
    state: &Arc<AppState>,
    client_tx: &UnboundedSender<String>,
    url: Option<&str>,
    mode: FetchMode,
) {
    let Some(url) = url else {
        let msg = json!({
            "type": "extract_audio_error",
            "error": "Missing 'url' field",
        });
        let _ = client_tx.send(msg.to_string());
        return;
    };
    // Captured before spawning, so a stop arriving right after still applies.
    let cancel = state.download_token().await;
    let state = state.clone();
    let tx = client_tx.clone();
    let url = url.to_string();
    tokio::spawn(async move {
        let outcome: Result<Value, DownloadError> =
            match classify_url(&url) {
                UrlKind::Video(video_id) => state
                    .extract_audio(&video_id, mode, &cancel)
                    .await
                    .map(|track| {
                        state.broadcast_tracks();
                        json!({ "type": "extract_audio_result", "track": track })
                    }),
                UrlKind::Playlist(list_id) => state
                    .import_playlist(&list_id, mode, &cancel)
                    .await
                    .map(|info| {
                        json!({
                            "type": "playlist_import_result",
                            "name": info.name,
                            "total": info.total,
                        })
                    }),
                UrlKind::Unknown => Err("Not a video or playlist URL of a supported site".into()),
            };
        let result = match outcome {
            Ok(result) => result,
            Err(DownloadError::Cancelled) => json!({ "type": "extract_audio_cancelled" }),
            Err(e) => json!({ "type": "extract_audio_error", "error": e.to_string() }),
        };
        let _ = tx.send(result.to_string());
    });
}
