//! Searching YouTube.

use super::{AppError, AppResult};
use crate::state::{AudioTrack, run_yt_dlp};
use axum::extract::Query;
use axum::response::Json;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    limit: Option<usize>,
}

/// GET /api/search?q=...&limit=8
///
/// --flat-playlist skips resolving each video, which keeps this to seconds.
pub async fn search_youtube(Query(query): Query<SearchQuery>) -> AppResult<Json<Value>> {
    let q = query.q.trim();
    if q.is_empty() {
        return Err(AppError::bad_request("Search query is empty"));
    }
    let limit = query.limit.unwrap_or(8).clamp(1, 20);

    let target = format!("ytsearch{limit}:{q}");
    let stdout = run_yt_dlp(
        &["--dump-json", "--flat-playlist", &target],
        std::time::Duration::from_secs(30),
    )
    .await
    .map_err(|e| AppError::internal(format!("Search failed: {e}")))?;

    let results: Vec<AudioTrack> = String::from_utf8_lossy(&stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|v| search_entry(&v))
        .collect();

    Ok(Json(json!({ "results": results })))
}

fn search_entry(v: &Value) -> Option<AudioTrack> {
    let id = v["id"].as_str()?;
    Some(AudioTrack {
        // Flat entries have inconsistent thumbnail formats.
        thumbnail: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
        ..AudioTrack::from_meta(id, v, 0.0, String::new())
    })
}

#[cfg(test)]
mod tests {
    use super::search_entry;
    use serde_json::json;

    #[test]
    fn search_entry_reads_flat_playlist_fields() {
        let entry = search_entry(&json!({
            "id": "dQw4w9WgXcQ", "title": "Song", "duration": 212.0, "channel": "Ch",
        }))
        .unwrap();
        assert_eq!((entry.title.as_str(), entry.duration), ("Song", 212));
        assert_eq!(entry.channel, "Ch");
        assert!(!entry.is_live);
        assert_eq!(
            entry.thumbnail,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg"
        );

        let live = json!({ "id": "dQw4w9WgXcQ", "uploader": "Up", "live_status": "is_live" });
        let entry = search_entry(&live).unwrap();
        assert_eq!(entry.title, "dQw4w9WgXcQ");
        assert_eq!(entry.channel, "Up");
        assert!(entry.is_live);

        assert!(search_entry(&json!({ "title": "x" })).is_none());
    }
}
