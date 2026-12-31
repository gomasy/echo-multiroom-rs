//! Registering an uploaded audio or video file as a track.
//!
//! ffmpeg may only read plain containers and local files: a playlist dressed up
//! as an MP3 could make it open other files or URLs. Title, artist and
//! thumbnail are written back as tags, to be recovered from if Redis is lost.

use super::model::AudioTrack;
use super::remux::run_ffmpeg;
use super::url::new_upload_id;
use super::ytdlp::DownloadError;
use super::{AppState, audio_file_name, now_f64};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const INPUT_LIMITS: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov,matroska,mp3,flac,wav,ogg,aac,aiff",
];
const TEXT_MAX_CHARS: usize = 200;

/// Inlined, as an `<img>` cannot send the API token.
const THUMBNAIL_PREFIX: &str = "data:image/jpeg;base64,";
/// Scaled before `thumbnail`, which buffers its frames and skips black ones.
const THUMBNAIL_FILTER: &str =
    "crop='min(iw,ih)':'min(iw,ih)',scale=160:160:out_range=full,format=yuv420p,thumbnail=5";
/// Passed to ffmpeg as one argument, which Linux caps at 128 KiB.
const THUMBNAIL_MAX_BYTES: usize = 48 * 1024;

/// The staging directory is removed on drop, so a disconnect leaves nothing
/// behind.
pub struct StagedUpload {
    id: String,
    dir: PathBuf,
}

impl StagedUpload {
    pub fn source_path(&self) -> PathBuf {
        self.dir.join("source")
    }

    /// None when the file holds no readable audio.
    pub async fn probe(&self) -> Option<Probed> {
        probe(&self.source_path()).await
    }
}

impl Drop for StagedUpload {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            tracing::warn!("Failed to remove {}: {e}", self.dir.display());
        }
    }
}

pub struct UploadInfo {
    pub title: Option<String>,
    pub channel: Option<String>,
    pub file_name: Option<String>,
}

impl AppState {
    pub async fn stage_upload(&self) -> Result<StagedUpload, String> {
        let id = new_upload_id();
        let dir = self.create_staging_dir(&id).await?;
        Ok(StagedUpload { id, dir })
    }

    pub async fn register_upload(
        self: &Arc<Self>,
        upload: StagedUpload,
        probed: Probed,
        info: UploadInfo,
        cancel: &CancellationToken,
    ) -> Result<AudioTrack, DownloadError> {
        let title = title_for(&info, &probed, &upload.id);
        let channel = clean(info.channel.as_deref())
            .or(probed.artist)
            .unwrap_or_default();
        let work = self.under_extract_slot(&upload.id, cancel, async |slot| {
            self.set_download_percent(&upload.id, 100.0).await;

            let thumbnail = if probed.has_video {
                video_thumbnail(&upload, probed.duration, cancel).await
            } else {
                String::new()
            };

            let file_name = audio_file_name(&upload.id);
            let staged = upload.dir.join(&file_name);
            let args = convert_args(
                &upload.source_path(),
                &staged,
                &title,
                &channel,
                &thumbnail,
                probed.copyable,
            );
            run_ffmpeg(args, cancel)
                .await
                .map_err(|e| e.context("Failed to convert the file"))?;
            // Measured on the result: a header can misstate the source's length.
            let duration = probe(&staged)
                .await
                .ok_or("The file holds no playable audio")?
                .duration;

            let output = self.cache_dir.join(&file_name);
            self.publish_download(cancel, &staged, &output).await?;
            let track = AudioTrack {
                title: title.clone(),
                channel,
                thumbnail,
                duration,
                ..AudioTrack::from_meta(
                    &upload.id,
                    &Value::Null,
                    now_f64(),
                    output.to_string_lossy().to_string(),
                )
            };
            self.register_track(&track, Some(&output), slot).await?;
            Ok(track)
        });
        self.with_progress(&upload.id, &title, work).await
    }
}

pub(super) async fn track_from_upload(id: &str, path: &Path, created_at: f64) -> AudioTrack {
    let probed = probe(path).await.unwrap_or_default();
    AudioTrack {
        title: probed.title.unwrap_or_else(|| id.to_string()),
        channel: probed.artist.unwrap_or_default(),
        thumbnail: probed.thumbnail.unwrap_or_default(),
        duration: probed.duration,
        ..AudioTrack::from_meta(
            id,
            &Value::Null,
            created_at,
            path.to_string_lossy().to_string(),
        )
    }
}

/// A frame from a tenth of the way in, past any opening titles, else the first.
/// Empty on failure, as the audio is still usable.
async fn video_thumbnail(
    upload: &StagedUpload,
    duration: u64,
    cancel: &CancellationToken,
) -> String {
    let mut result = grab_frame(upload, duration / 10, cancel).await;
    if result.is_err() && duration >= 10 {
        result = grab_frame(upload, 0, cancel).await;
    }
    result
        .inspect_err(|e| tracing::warn!("No thumbnail for {}: {e}", upload.id))
        .unwrap_or_default()
}

async fn grab_frame(
    upload: &StagedUpload,
    start_secs: u64,
    cancel: &CancellationToken,
) -> Result<String, DownloadError> {
    let output = upload.dir.join("thumbnail.jpg");
    let args = thumbnail_args(&upload.source_path(), &output, start_secs);
    run_ffmpeg(args, cancel).await?;
    // ffmpeg can succeed without decoding a frame.
    let jpeg = tokio::fs::read(&output)
        .await
        .map_err(|e| format!("Failed to read the frame: {e}"))?;
    if jpeg.is_empty() || jpeg.len() > THUMBNAIL_MAX_BYTES {
        return Err(format!("Unusable frame of {} bytes", jpeg.len()).into());
    }
    Ok(format!("{THUMBNAIL_PREFIX}{}", STANDARD.encode(jpeg)))
}

fn thumbnail_args(source: &Path, output: &Path, start_secs: u64) -> Vec<OsString> {
    let mut args: Vec<OsString> = INPUT_LIMITS.map(Into::into).to_vec();
    // Decoding keyframes alone is far cheaper.
    args.extend(["-skip_frame", "nokey", "-noaccurate_seek", "-ss"].map(Into::into));
    args.extend([start_secs.to_string().into(), "-i".into(), source.into()]);
    // "V" leaves out cover art.
    args.extend(["-map", "0:V:0", "-vf", THUMBNAIL_FILTER].map(Into::into));
    args.extend(["-frames:v", "1", "-update", "1", "-q:v", "4"].map(Into::into));
    args.push(output.into());
    args
}

/// The title typed, else the file's own tag, else its name.
fn title_for(info: &UploadInfo, probed: &Probed, id: &str) -> String {
    clean(info.title.as_deref())
        .or_else(|| probed.title.clone())
        .or_else(|| {
            let name = info.file_name.as_deref()?;
            clean(Path::new(name).file_stem()?.to_str())
        })
        .unwrap_or_else(|| id.to_string())
}

fn clean(text: Option<&str>) -> Option<String> {
    let text: String = text?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text: String = text.trim().chars().take(TEXT_MAX_CHARS).collect();
    (!text.is_empty()).then_some(text)
}

/// Audio only (cover art is a video stream), copied or encoded, tagged with what the library shows.
fn convert_args(
    source: &Path,
    output: &Path,
    title: &str,
    channel: &str,
    thumbnail: &str,
    copy: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = INPUT_LIMITS.map(Into::into).to_vec();
    args.extend(["-i".into(), source.into()]);
    args.extend(
        [
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
        ]
        .map(Into::into),
    );
    args.extend(["-metadata".into(), format!("title={title}").into()]);
    args.extend(["-metadata".into(), format!("artist={channel}").into()]);
    args.extend(["-metadata".into(), format!("comment={thumbnail}").into()]);
    let codec: &[&str] = if copy {
        &["-c:a", "copy"]
    } else {
        &[
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-af",
            "aformat=sample_rates=48000|44100:channel_layouts=stereo",
        ]
    };
    args.extend(codec.iter().map(Into::into));
    args.extend(["-movflags".into(), "+faststart".into(), output.into()]);
    args
}

#[derive(Debug, Default, PartialEq)]
pub struct Probed {
    /// AAC at a rate and channel count every Echo plays.
    copyable: bool,
    duration: u64,
    title: Option<String>,
    artist: Option<String>,
    /// Cover art does not count.
    has_video: bool,
    /// As written by [`convert_args`].
    thumbnail: Option<String>,
}

async fn probe(path: &Path) -> Option<Probed> {
    let output = tokio::process::Command::new("ffprobe")
        .args(["-v", "error"])
        .args(INPUT_LIMITS)
        .arg("-show_entries")
        .arg(
            "stream=codec_type,codec_name,sample_rate,channels\
             :stream_disposition=attached_pic:stream_tags=title,artist\
             :format=duration:format_tags=title,artist,comment",
        )
        .args(["-of", "json"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .inspect_err(|e| tracing::warn!("Failed to run ffprobe: {e}"))
        .ok()?;
    parse_probe(&serde_json::from_slice(&output.stdout).ok()?)
}

fn parse_probe(v: &Value) -> Option<Probed> {
    let streams = v["streams"].as_array()?;
    let stream = streams.iter().find(|s| s["codec_type"] == "audio")?;
    // Ogg keeps its tags on the stream, and the case of a key varies by format.
    let tag = |name: &str| {
        [&v["format"]["tags"], &stream["tags"]]
            .into_iter()
            .filter_map(Value::as_object)
            .flatten()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.as_str())
    };
    Some(Probed {
        copyable: stream["codec_name"] == "aac"
            && matches!(stream["sample_rate"].as_str(), Some("44100" | "48000"))
            && matches!(stream["channels"].as_u64(), Some(1 | 2)),
        duration: v["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse::<f64>().ok())
            .map_or(0, |d| d as u64),
        title: clean(tag("title")),
        artist: clean(tag("artist")),
        has_video: streams
            .iter()
            .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1),
        thumbnail: tag("comment")
            .filter(|c| c.starts_with(THUMBNAIL_PREFIX))
            .map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tags_are_read_from_wherever_the_format_keeps_them() {
        let probed = parse_probe(&json!({
            "streams": [{ "codec_type": "audio", "codec_name": "vorbis", "tags": { "ARTIST": "A" } }],
            "format": { "duration": "61.9", "tags": { "title": " T\n" } },
        }));
        assert_eq!(
            probed,
            Some(Probed {
                copyable: false,
                duration: 61,
                title: Some("T".into()),
                artist: Some("A".into()),
                has_video: false,
                thumbnail: None,
            })
        );
        assert_eq!(parse_probe(&json!({ "streams": [] })), None);
    }

    #[test]
    fn only_aac_every_echo_plays_is_copied() {
        for (codec, rate, channels, copyable) in [
            ("aac", "44100", 2, true),
            ("aac", "96000", 2, false),
            ("aac", "48000", 6, false),
            ("mp3", "44100", 2, false),
        ] {
            let stream = json!({
                "codec_type": "audio",
                "codec_name": codec,
                "sample_rate": rate,
                "channels": channels,
            });
            let probed = parse_probe(&json!({ "streams": [stream] })).unwrap();
            assert_eq!(probed.copyable, copyable, "{codec} {rate} {channels}");
        }
    }

    #[test]
    fn only_a_real_video_stream_counts_as_video() {
        let has_video = |attached_pic: u8| {
            let video = json!({
                "codec_type": "video",
                "disposition": { "attached_pic": attached_pic },
            });
            let audio = json!({ "codec_type": "audio", "codec_name": "aac" });
            parse_probe(&json!({ "streams": [video, audio] })).map(|p| p.has_video)
        };
        assert_eq!(has_video(0), Some(true));
        assert_eq!(has_video(1), Some(false));
        let silent = json!({ "streams": [{ "codec_type": "video" }] });
        assert_eq!(parse_probe(&silent), None);
    }

    #[test]
    fn only_our_own_comment_is_read_back_as_a_thumbnail() {
        let thumbnail = |comment: &str| {
            parse_probe(&json!({
                "streams": [{ "codec_type": "audio" }],
                "format": { "tags": { "comment": comment } },
            }))
            .and_then(|p| p.thumbnail)
        };
        let ours = format!("{THUMBNAIL_PREFIX}{}", "A".repeat(TEXT_MAX_CHARS * 2));
        assert_eq!(thumbnail(&ours), Some(ours.clone()));
        assert_eq!(thumbnail("https://example.com/a.jpg"), None);
    }

    #[test]
    fn a_title_falls_back_to_the_tag_and_then_the_file_name() {
        let mut info = UploadInfo {
            title: Some("Typed".into()),
            channel: None,
            file_name: Some("my song.final.mp3".into()),
        };
        let mut probed = Probed {
            title: Some("Tagged".into()),
            ..Probed::default()
        };
        assert_eq!(title_for(&info, &probed, "id"), "Typed");
        info.title = Some("  ".into());
        assert_eq!(title_for(&info, &probed, "id"), "Tagged");
        probed.title = None;
        assert_eq!(title_for(&info, &probed, "id"), "my song.final");
    }
}
