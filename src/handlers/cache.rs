//! The state of the audio cache, and repairing it.

use super::{AppError, AppResult, client_locale, job_started};
use crate::state::{AppState, CacheReport};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Json;
use rust_i18n::t;
use serde_json::{Value, json};
use std::sync::Arc;

/// GET /api/cache
pub async fn cache_status(State(state): State<Arc<AppState>>) -> AppResult<Json<CacheReport>> {
    state.cache_report().await.map(Json).map_err(scan_error)
}

fn scan_error(e: redis::RedisError) -> AppError {
    AppError::internal(format!("Failed to read the library: {e}"))
}

/// POST /api/cache/cleanup
pub async fn cleanup_cache(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let (removed, freed) = state.remove_orphans().await.map_err(scan_error)?;
    let locale = client_locale(&headers);
    Ok(Json(json!({
        "status": "ok",
        "removed": removed,
        "freed_bytes": freed,
        "message": t!("api_cache_cleaned", locale = &locale, count = removed),
    })))
}

/// POST /api/cache/repair
///
/// Re-downloads tracks whose cache file is gone. Uploads are left out.
pub async fn repair_cache(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let track_ids: Vec<String> = state
        .cache_report()
        .await
        .map_err(scan_error)?
        .missing
        .into_iter()
        .filter(|t| !t.is_upload())
        .map(|t| t.id)
        .collect();
    let total = track_ids.len();
    if total > 0 {
        state
            .start_track_recovery(track_ids, Default::default())
            .await;
    }
    let locale = client_locale(&headers);
    Ok(job_started(
        total,
        &t!("api_cache_repair_started", locale = &locale, count = total),
    ))
}
