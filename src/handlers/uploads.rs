//! Adding a track from an audio file sent by the browser.

use super::{AppError, AppResult};
use crate::state::{AppState, StagedUpload, UploadInfo};
use axum::extract::{Query, Request, State};
use axum::http::header;
use axum::response::Json;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize)]
pub struct UploadQuery {
    title: Option<String>,
    channel: Option<String>,
    filename: Option<String>,
}

/// POST /api/tracks/upload?title=&channel=&filename=
///
/// The request body is the file itself. Replies once the track is registered.
pub async fn upload_track(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UploadQuery>,
    request: Request,
) -> AppResult<Json<Value>> {
    let announced = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if announced.is_some_and(|len| len > MAX_UPLOAD_BYTES) {
        return Err(too_large());
    }
    let cancel = state.download_token().await;
    let upload = state.stage_upload().await.map_err(AppError::internal)?;
    receive(request, &upload).await?;
    let probed = upload
        .probe()
        .await
        .ok_or_else(|| AppError::bad_request("The file is not a supported audio file"))?;

    let info = UploadInfo {
        title: query.title,
        channel: query.channel,
        file_name: query.filename,
    };
    // On its own task, so a client leaving now still gets its track and the
    // progress entry is always closed.
    let worker = state.clone();
    let track =
        tokio::spawn(async move { worker.register_upload(upload, probed, info, &cancel).await })
            .await
            .map_err(|e| AppError::internal(format!("Upload task failed: {e}")))?
            .map_err(|e| AppError::internal(e.to_string()))?;
    state.broadcast_tracks();
    Ok(Json(json!({ "status": "ok", "track": track })))
}

fn too_large() -> AppError {
    AppError::payload_too_large(format!(
        "The file is larger than {} MiB",
        MAX_UPLOAD_BYTES / (1024 * 1024)
    ))
}

async fn receive(request: Request, upload: &StagedUpload) -> AppResult<()> {
    let write_error = |e: std::io::Error| AppError::internal(format!("Failed to save file: {e}"));
    let mut file = tokio::fs::File::create(upload.source_path())
        .await
        .map_err(write_error)?;
    let mut body = request.into_body().into_data_stream();
    let mut received = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk =
            chunk.map_err(|e| AppError::bad_request(format!("Upload was interrupted: {e}")))?;
        received += chunk.len() as u64;
        // A chunked body announces no length.
        if received > MAX_UPLOAD_BYTES {
            return Err(too_large());
        }
        file.write_all(&chunk).await.map_err(write_error)?;
    }
    if received == 0 {
        return Err(AppError::bad_request("The file is empty"));
    }
    file.flush().await.map_err(write_error)
}
