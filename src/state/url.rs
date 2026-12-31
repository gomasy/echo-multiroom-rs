//! Recognizing the URLs of supported sites, and naming what they point at.
//!
//! A track ID says which site it belongs to: a bare 11-character ID is a
//! YouTube video, anything else is `{site}.{native id}` (YouTube IDs never
//! contain a dot). [`watch_url`] rebuilds the URL from the ID alone, so a
//! user-supplied URL is never handed to yt-dlp as-is, and a cache filename or
//! an export is enough to find the video again.

use super::time_id;

pub enum UrlKind {
    /// The track ID.
    Video(String),
    /// The YouTube playlist ID.
    Playlist(String),
    Unknown,
}

const UPLOAD_PREFIX: &str = "upload.";

/// IDs become file names, capped at 255 bytes, and staging adds a suffix.
const TRACK_ID_MAX_BYTES: usize = 200;

/// The canonical watch URL for a track ID, or None for an upload or a malformed
/// ID. This is what validates site IDs.
pub(crate) fn watch_url(track_id: &str) -> Option<String> {
    if is_video_id(track_id) {
        return Some(format!("https://www.youtube.com/watch?v={track_id}"));
    }
    if track_id.len() > TRACK_ID_MAX_BYTES {
        return None;
    }
    let (site, id) = track_id.split_once('.')?;
    match site {
        "nico" => {
            let digits = ["sm", "nm", "so"]
                .iter()
                .find_map(|prefix| id.strip_prefix(prefix))
                .unwrap_or(id);
            is_digits(digits).then(|| format!("https://www.nicovideo.jp/watch/{id}"))
        }
        "twitch" => is_digits(id).then(|| format!("https://www.twitch.tv/videos/{id}")),
        "twitchclip" => is_slug(id).then(|| format!("https://clips.twitch.tv/{id}")),
        "twitchlive" => is_slug(id).then(|| format!("https://www.twitch.tv/{id}")),
        "soundcloud" => {
            let parts: Vec<&str> = id.split('.').collect();
            // The third part is the secret token of a private track.
            let known_shape = match parts[..] {
                [_, _] => true,
                [_, _, secret] => secret.starts_with("s-"),
                _ => false,
            };
            (known_shape && parts.iter().all(|part| is_slug(part)))
                .then(|| format!("https://soundcloud.com/{}", parts.join("/")))
        }
        "bilibili" => {
            let (video, query) = match id.split_once('.') {
                Some((video, part)) if is_digits(part) => (video, format!("?p={part}")),
                Some(_) => return None,
                None => (id, String::new()),
            };
            let valid = video
                .strip_prefix("BV")
                .is_some_and(|rest| rest.len() == 10 && is_alphanumeric(rest))
                || video.strip_prefix("av").is_some_and(is_digits);
            valid.then(|| format!("https://www.bilibili.com/video/{video}{query}"))
        }
        "dailymotion" => {
            is_alphanumeric(id).then(|| format!("https://www.dailymotion.com/video/{id}"))
        }
        _ => None,
    }
}

pub(crate) fn new_upload_id() -> String {
    format!("{UPLOAD_PREFIX}{}", time_id())
}

/// Whether the ID names an upload. Its file is the only copy, so it can be
/// neither fetched again nor streamed.
pub fn is_upload_id(track_id: &str) -> bool {
    track_id.len() <= TRACK_ID_MAX_BYTES
        && track_id
            .strip_prefix(UPLOAD_PREFIX)
            .is_some_and(is_alphanumeric)
}

/// Whether this is an ID the library could hold.
pub(crate) fn is_track_id(s: &str) -> bool {
    is_upload_id(s) || watch_url(s).is_some()
}

/// Classify a URL as video, playlist, or unknown. URLs containing both a video
/// ID and a playlist ID (e.g. a watch URL during playlist playback) are treated
/// as video for backward compatibility.
pub fn classify_url(url: &str) -> UrlKind {
    if let Some(track_id) = extract_video_id(url).or_else(|| extract_site_id(url)) {
        UrlKind::Video(track_id)
    } else if let Some(list_id) = extract_playlist_id(url) {
        UrlKind::Playlist(list_id)
    } else {
        UrlKind::Unknown
    }
}

/// Parse an HTTP(S) URL, with or without its scheme.
fn parse_http_url(value: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(value)
        .or_else(|_| url::Url::parse(&format!("https://{value}")))
        .ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

/// Parse an HTTP(S) URL on one of YouTube's hosts. This and
/// [`extract_site_id`] are the authoritative host checks; keep SUPPORTED_HOSTS
/// in front/src/components/UrlInput.tsx, which mirrors them, in sync.
fn parse_youtube_url(value: &str) -> Option<url::Url> {
    let parsed = parse_http_url(value)?;
    matches!(
        parsed.host_str()?,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
    .then_some(parsed)
}

/// The track ID a URL on a supported site other than YouTube points at.
fn extract_site_id(url: &str) -> Option<String> {
    let parsed = parse_http_url(url)?;
    // A trailing slash leaves an empty last segment.
    let path: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let id = match (parsed.host_str()?, &path[..]) {
        (
            "nicovideo.jp" | "www.nicovideo.jp" | "sp.nicovideo.jp" | "embed.nicovideo.jp",
            ["watch", id],
        )
        | ("nico.ms", [id]) => format!("nico.{id}"),
        ("clips.twitch.tv", [slug]) => format!("twitchclip.{slug}"),
        ("twitch.tv" | "www.twitch.tv" | "m.twitch.tv", path) => match path {
            ["videos", id] => format!("twitch.{id}"),
            [_, "clip", slug] => format!("twitchclip.{slug}"),
            [page] if TWITCH_PAGES.contains(page) => return None,
            [channel] => format!("twitchlive.{}", channel.to_ascii_lowercase()),
            _ => return None,
        },
        (
            "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com",
            [user, track, rest @ ..],
        ) => {
            if SOUNDCLOUD_PAGES.contains(user) || SOUNDCLOUD_USER_PAGES.contains(track) {
                return None;
            }
            // Only the secret token is case-sensitive.
            let base = format!("soundcloud.{user}.{track}").to_ascii_lowercase();
            match rest {
                [] => base,
                [secret] => format!("{base}.{secret}"),
                _ => return None,
            }
        }
        ("bilibili.com" | "www.bilibili.com" | "m.bilibili.com", ["video", id]) => {
            // Each part of a multi-part video is a video of its own.
            match parsed.query_pairs().find(|(key, _)| key == "p") {
                Some((_, part)) if part != "1" => format!("bilibili.{id}.{part}"),
                _ => format!("bilibili.{id}"),
            }
        }
        ("dailymotion.com" | "www.dailymotion.com", ["video", id]) | ("dai.ly", [id]) => {
            format!("dailymotion.{id}")
        }
        _ => return None,
    };
    watch_url(&id).is_some().then_some(id)
}

/// Pages at the top level of twitch.tv that are not channels.
const TWITCH_PAGES: [&str; 6] = [
    "directory",
    "downloads",
    "search",
    "settings",
    "subscriptions",
    "videos",
];

/// Pages at the top level of soundcloud.com that are not users.
const SOUNDCLOUD_PAGES: [&str; 6] = ["charts", "discover", "pages", "search", "stream", "you"];

/// Pages below a SoundCloud user that are not tracks.
const SOUNDCLOUD_USER_PAGES: [&str; 9] = [
    "albums",
    "comments",
    "followers",
    "following",
    "likes",
    "popular-tracks",
    "reposts",
    "sets",
    "tracks",
];

/// Extract a YouTube playlist ID from the list= parameter. Whether the list can
/// be expanded is left to yt-dlp, so auth-gated lists such as WL remain valid.
fn extract_playlist_id(url: &str) -> Option<String> {
    let parsed = parse_youtube_url(url)?;
    if parsed.host_str()? == "youtu.be" {
        return None;
    }
    parsed
        .query_pairs()
        .find(|(key, value)| key == "list" && is_playlist_id(value))
        .map(|(_, value)| value.into_owned())
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_alphanumeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_slug(s: &str) -> bool {
    !s.is_empty() && is_id_chars(s)
}

/// Character set shared by YouTube video and playlist IDs.
fn is_id_chars(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A YouTube video ID.
pub(crate) fn is_video_id(s: &str) -> bool {
    s.len() == 11 && is_id_chars(s)
}

fn extract_video_id(url: &str) -> Option<String> {
    let parsed = parse_youtube_url(url)?;
    let host = parsed.host_str()?;
    let candidate = if host == "youtu.be" {
        parsed.path_segments()?.next()
    } else if parsed.path() == "/watch" {
        return parsed
            .query_pairs()
            .find(|(key, value)| key == "v" && is_video_id(value))
            .map(|(_, value)| value.into_owned());
    } else {
        let mut segments = parsed.path_segments()?;
        match (segments.next(), segments.next()) {
            (Some("embed" | "shorts" | "live"), id) => id,
            _ => None,
        }
    }?;

    is_video_id(candidate).then(|| candidate.to_string())
}

pub(crate) fn is_playlist_id(value: &str) -> bool {
    value.len() >= 2 && is_id_chars(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_id_from_url_variants() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "www.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(
                extract_video_id(url).as_deref(),
                Some("dQw4w9WgXcQ"),
                "failed for {url}"
            );
        }
        assert_eq!(extract_video_id("https://example.com/watch?v=x"), None);
        assert_eq!(
            extract_video_id("http://127.0.0.1/youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_video_id("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_video_id("HTTPS://WWW.YOUTUBE.COM/watch?feature=share&v=dQw4w9WgXcQ")
                .as_deref(),
            Some("dQw4w9WgXcQ")
        );
        // The ID format check the extraction rests on
        assert!(is_video_id("dQw4w9WgXcQ"));
        assert!(!is_video_id("short"));
        assert!(!is_video_id("dQw4w9WgXcQ-too-long"));
    }

    #[test]
    fn classifies_urls() {
        match classify_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ") {
            UrlKind::Video(id) => assert_eq!(id, "dQw4w9WgXcQ"),
            _ => panic!("expected video"),
        }
        // Both v= and list= reads as a video
        assert!(matches!(
            classify_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL0123456789abcdefghij"),
            UrlKind::Video(_)
        ));
        match classify_url("https://www.youtube.com/playlist?list=PL0123456789abcdefghij") {
            UrlKind::Playlist(id) => assert_eq!(id, "PL0123456789abcdefghij"),
            _ => panic!("expected playlist"),
        }
        // list= without v= is a playlist too
        assert!(matches!(
            classify_url("https://www.youtube.com/watch?list=PL0123456789abcdefghij"),
            UrlKind::Playlist(_)
        ));
        // Short special IDs like WL are accepted; expansion is yt-dlp's problem
        assert!(matches!(
            classify_url("https://www.youtube.com/playlist?list=WL"),
            UrlKind::Playlist(_)
        ));
        assert!(matches!(
            classify_url("https://example.com/watch?v=x"),
            UrlKind::Unknown
        ));
        assert!(matches!(
            classify_url("https://www.youtube.com/feed/library"),
            UrlKind::Unknown
        ));
        assert!(matches!(
            classify_url("https://youtube.com.evil.example/playlist?list=PL0123456789abcdefghij"),
            UrlKind::Unknown
        ));
    }

    /// The ID a URL is given, and the URL that ID is fetched from.
    fn resolved(url: &str) -> Option<(String, String)> {
        match classify_url(url) {
            UrlKind::Video(id) => {
                let watch = watch_url(&id).expect("a classified ID has a URL");
                Some((id, watch))
            }
            _ => None,
        }
    }

    #[test]
    fn supported_sites_resolve_to_an_id_and_back() {
        for (url, id, watch) in [
            (
                "https://www.nicovideo.jp/watch/sm9?ref=x",
                "nico.sm9",
                "https://www.nicovideo.jp/watch/sm9",
            ),
            (
                "nico.ms/so123",
                "nico.so123",
                "https://www.nicovideo.jp/watch/so123",
            ),
            (
                "https://www.twitch.tv/videos/6528877",
                "twitch.6528877",
                "https://www.twitch.tv/videos/6528877",
            ),
            (
                "https://www.twitch.tv/ea/clip/Faint-Gull_1",
                "twitchclip.Faint-Gull_1",
                "https://clips.twitch.tv/Faint-Gull_1",
            ),
            (
                "https://twitch.tv/SomeOne/",
                "twitchlive.someone",
                "https://www.twitch.tv/someone",
            ),
            (
                "https://soundcloud.com/Forss/flickermood",
                "soundcloud.forss.flickermood",
                "https://soundcloud.com/forss/flickermood",
            ),
            (
                "https://soundcloud.com/a/b/s-AbC",
                "soundcloud.a.b.s-AbC",
                "https://soundcloud.com/a/b/s-AbC",
            ),
            (
                "https://www.bilibili.com/video/BV1bK411W797/?p=2",
                "bilibili.BV1bK411W797.2",
                "https://www.bilibili.com/video/BV1bK411W797?p=2",
            ),
            // The first part is the video itself, not a second entry for it
            (
                "https://www.bilibili.com/video/BV1bK411W797?p=1",
                "bilibili.BV1bK411W797",
                "https://www.bilibili.com/video/BV1bK411W797",
            ),
            (
                "https://dai.ly/x5kesuj",
                "dailymotion.x5kesuj",
                "https://www.dailymotion.com/video/x5kesuj",
            ),
        ] {
            assert_eq!(
                resolved(url),
                Some((id.to_string(), watch.to_string())),
                "failed for {url}"
            );
        }
    }

    #[test]
    fn pages_that_are_not_videos_are_unknown() {
        for url in [
            "https://www.nicovideo.jp/ranking",
            "https://www.twitch.tv/directory",
            "https://www.twitch.tv/videos",
            "https://soundcloud.com/forss",
            "https://soundcloud.com/forss/sets/ecclesia",
            "https://soundcloud.com/forss/likes",
            "https://soundcloud.com/a/b/not-a-secret",
            "https://www.bilibili.com/video/BVshort",
            "https://www.bilibili.com/video/BV1bK411W797?p=2x",
            "https://nicovideo.jp.evil.example/watch/sm9",
            "http://127.0.0.1/watch/sm9",
            "ftp://nico.ms/sm9",
        ] {
            assert!(resolved(url).is_none(), "accepted {url}");
        }
    }

    #[test]
    fn a_track_id_is_safe_as_a_file_name_and_a_token() {
        for id in [
            "nico.sm9/../../x",
            "nico.../x",
            "nico.sm",
            "soundcloud.a.b#c",
            "soundcloud.a..b",
            "dailymotion.%(id)s",
            "upload.",
            "upload.a/b",
            "other.abc",
            "",
        ] {
            assert!(!is_track_id(id), "accepted {id}");
        }
        assert!(!is_track_id(&format!("dailymotion.{}", "x".repeat(300))));
        assert!(is_track_id("dQw4w9WgXcQ"));
    }

    #[test]
    fn an_upload_has_nowhere_to_be_fetched_from() {
        let id = new_upload_id();
        assert!(is_track_id(&id));
        assert_eq!(watch_url(&id), None);
    }
}
