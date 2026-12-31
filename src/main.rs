mod alexa;
mod auth;
mod handlers;
mod locale;
mod state;
mod static_files;

rust_i18n::i18n!("locales", fallback = "en");

pub const VERSION: &str = concat!(
    "v",
    env!("CARGO_PKG_VERSION"),
    "-",
    env!("GIT_HASH"),
    " (",
    env!("BUILD_DATE"),
    ")",
);

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{delete, get, patch, post};
use state::AppState;
use std::net::SocketAddr;
use std::process;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// An export of a large library outgrows axum's 2 MB default.
const IMPORT_MAX_BYTES: usize = 64 * 1024 * 1024;
/// A live relay never ends by itself, so open responses are not waited for longer.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dotenv_loaded = dotenvy::dotenv().is_ok();

    tracing_subscriber::fmt()
        .with_target(false)
        .with_level(true)
        .init();

    let api_token = std::env::var("API_TOKEN").ok().filter(|s| !s.is_empty());
    let auth_enabled = api_token.is_some();
    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| die("REDIS_URL must be set"));
    let listen_addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8888".to_string());
    let addr: SocketAddr = listen_addr.parse().unwrap_or_else(|_| {
        die(format!(
            "LISTEN_ADDR is not a valid socket address: {listen_addr}"
        ))
    });

    let state = AppState::new(api_token, &redis_url)
        .await
        .unwrap_or_else(|e| die(e));

    state.clear_download_staging().await;
    state.restore_sleep_timer().await;

    let app = Router::new()
        .route("/api/audio/{audio_id}/stream", get(handlers::stream_audio))
        .route("/api/audio/{audio_id}/live", get(handlers::live_audio))
        .route("/api/audio/{audio_id}/relay", get(handlers::relay_audio))
        .route("/api/audio/{audio_id}/url", get(handlers::audio_url))
        .route("/api/search", get(handlers::search_youtube))
        .route("/api/tracks", get(handlers::list_tracks))
        .route("/api/tracks/upload", post(handlers::upload_track))
        .route("/api/tracks/reorder", post(handlers::reorder_track))
        .route(
            "/api/tracks/bulk-delete",
            post(handlers::bulk_delete_tracks),
        )
        .route(
            "/api/tracks/refresh-metadata",
            post(handlers::refresh_tracks_metadata),
        )
        .route("/api/tracks/download", post(handlers::download_tracks))
        .route("/api/tracks/release", post(handlers::release_tracks))
        .route("/api/tracks/{track_id}", delete(handlers::delete_track))
        .route(
            "/api/playlists",
            get(handlers::list_playlists).post(handlers::create_playlist),
        )
        .route("/api/playlists/reorder", post(handlers::reorder_playlist))
        .route(
            "/api/playlists/{playlist_id}",
            patch(handlers::rename_playlist).delete(handlers::delete_playlist),
        )
        .route(
            "/api/playlists/{playlist_id}/sync",
            post(handlers::sync_playlist),
        )
        .route(
            "/api/playlists/{playlist_id}/tracks",
            post(handlers::add_playlist_track),
        )
        .route(
            "/api/playlists/{playlist_id}/tracks/bulk",
            post(handlers::bulk_add_playlist_tracks),
        )
        .route(
            "/api/playlists/{playlist_id}/tracks/bulk-remove",
            post(handlers::bulk_remove_playlist_tracks),
        )
        .route(
            "/api/playlists/{playlist_id}/tracks/{track_id}",
            delete(handlers::remove_playlist_track),
        )
        .route("/api/devices", get(handlers::get_devices))
        .route("/api/devices/{device_id}", delete(handlers::delete_device))
        .route("/api/play", post(handlers::play_on_devices))
        .route("/api/play-all", post(handlers::play_on_all))
        .route("/api/queue", post(handlers::queue_next))
        .route(
            "/api/devices/{device_id}/queue",
            delete(handlers::clear_queue),
        )
        .route(
            "/api/devices/{device_id}/queue/{entry}",
            delete(handlers::remove_queue_item),
        )
        .route(
            "/api/devices/{device_id}/pending",
            delete(handlers::cancel_pending),
        )
        .route("/api/devices/{device_id}/seek", post(handlers::seek_device))
        .route(
            "/api/devices/{device_id}/sync",
            post(handlers::sync_devices),
        )
        .route("/api/devices/{device_id}/stop", post(handlers::stop_device))
        .route("/api/cache", get(handlers::cache_status))
        .route("/api/cache/cleanup", post(handlers::cleanup_cache))
        .route("/api/cache/repair", post(handlers::repair_cache))
        .route("/api/library/export", get(handlers::export_library))
        .route(
            "/api/library/import",
            post(handlers::import_library).layer(DefaultBodyLimit::max(IMPORT_MAX_BYTES)),
        )
        .route("/alexa", post(handlers::alexa_webhook))
        .route(auth::WS_PATH, get(handlers::ws_upgrade))
        // Only the routes above are wrapped: the static files stay public so
        // the login prompt can load.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .merge(static_files::router())
        .with_state(state);

    println!("══════════════════════════════════════════");
    println!("  Echo MultiRoom Server {VERSION}");
    if dotenv_loaded {
        println!("  Config   → loaded .env");
    }
    println!("  Redis    = {}", redact_url(&redis_url));
    println!("  Web UI   → http://localhost:{}", addr.port());
    println!("  Alexa    → POST /alexa");
    match alexa::skill_id() {
        Some(id) => println!("  Skill ID = {id}"),
        None => println!("  Skill ID → any (set ALEXA_SKILL_ID to restrict)"),
    }
    if auth_enabled {
        println!("  Auth     → API_TOKEN is set");
    } else {
        println!("  Auth     → disabled (set API_TOKEN to enable)");
    }
    println!("══════════════════════════════════════════");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("Listening on {}", addr);
    let shutdown = CancellationToken::new();
    let server =
        axum::serve(listener, app).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    tokio::select! {
        result = server => result?,
        () = async {
            shutdown_signal().await;
            shutdown.cancel();
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => tracing::warn!("Closing connections still open"),
    }
    Ok(())
}

async fn shutdown_signal() {
    // Without SIGTERM, `None` disables the branch below and leaves Ctrl-C.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .inspect_err(|e| tracing::warn!("Cannot listen for SIGTERM: {e}; Ctrl-C only"))
        .ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        Some(_) = async { Some(sigterm.as_mut()?.recv().await) } => {}
    }
    tracing::info!("Shutting down...");
}

pub(crate) fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("Error: {msg}");
    process::exit(1);
}

/// Redact user credentials from a URL for log output.
pub(crate) fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://***@{host}{path}"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::redact_url;

    #[test]
    fn redacts_userinfo_only() {
        assert_eq!(
            redact_url("redis://user:pass@localhost:6379/0"),
            "redis://***@localhost:6379/0"
        );
        assert_eq!(
            redact_url("redis://:pass@localhost:6379/0"),
            "redis://***@localhost:6379/0"
        );
        assert_eq!(
            redact_url("rediss://user:pass@localhost:6379"),
            "rediss://***@localhost:6379"
        );
        assert_eq!(redact_url("redis://localhost/"), "redis://localhost/");
    }
}
