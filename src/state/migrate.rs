//! Moving the keys of a library stored under the project's former name.

use super::*;
use redis::AsyncCommands;

const LEGACY_PREFIX: &str = "youtube:";

const KEYS: [&str; 9] = [
    REDIS_KEY_ACTIVE_PLAYLIST,
    REDIS_KEY_DEVICES,
    REDIS_KEY_PLAYBACK_MODE,
    REDIS_KEY_PLAYLISTS,
    REDIS_KEY_PLAYLISTS_ORDER,
    REDIS_KEY_SLEEP_TIMER,
    REDIS_KEY_STREAM_SECRET,
    REDIS_KEY_TRACKS,
    REDIS_KEY_TRACKS_ORDER,
];
/// Prefixes of the keys that end in `:{id}`.
const FAMILIES: [&str; 4] = [
    REDIS_PENDING_PREFIX,
    REDIS_PLAYLIST_PREFIX,
    REDIS_PLAYLIST_SEEN_PREFIX,
    REDIS_QUEUE_PREFIX,
];

/// Returns 1 when renamed, 0 when the new name is taken, -1 when the key is
/// gone (moved by another starting instance).
const RENAME_SCRIPT: &str = r"
    if redis.call('EXISTS', KEYS[1]) == 0 then
        return -1
    end
    return redis.call('RENAMENX', KEYS[1], KEYS[2])
";

/// Rename the keys left under the former name; TTLs are kept. Must run before
/// anything else reads Redis, and an error must stop the startup: a new library
/// would otherwise take the names the old one is to move to.
pub(super) async fn migrate_legacy_keys(conn: &mut ConnectionManager) -> redis::RedisResult<()> {
    // Collected first, since renaming mid-scan can make SCAN miss keys.
    let mut found = Vec::new();
    let mut iter = conn
        .scan_match::<_, String>(format!("{LEGACY_PREFIX}*"))
        .await?;
    while let Some(key) = iter.next_item().await {
        found.push(key?);
    }
    drop(iter);

    let script = redis::Script::new(RENAME_SCRIPT);
    let mut moved = 0;
    for old in &found {
        let Some(new) = migrated_key(old) else {
            continue;
        };
        match script.key(old).key(&new).invoke_async::<i64>(conn).await? {
            1 => moved += 1,
            0 => tracing::warn!("Not migrating the Redis key {old}: {new} already exists"),
            _ => {}
        }
    }
    if moved > 0 {
        tracing::info!("Migrated {moved} Redis key(s) to {REDIS_KEY_PREFIX}*");
    }
    Ok(())
}

/// The new name of a legacy key, or None if it belongs to another application.
fn migrated_key(old: &str) -> Option<String> {
    let new = format!("{REDIS_KEY_PREFIX}{}", old.strip_prefix(LEGACY_PREFIX)?);
    let ours = KEYS.contains(&new.as_str())
        || FAMILIES
            .iter()
            .any(|f| new.strip_prefix(f).is_some_and(|id| id.starts_with(':')));
    ours.then_some(new)
}

#[cfg(test)]
mod tests {
    use super::migrated_key;

    #[test]
    fn only_keys_of_this_application_are_renamed() {
        for (old, new) in [
            ("youtube:tracks", Some("multiroom:tracks")),
            ("youtube:queue:a:b", Some("multiroom:queue:a:b")),
            (
                "youtube:playlist_seen:pl1",
                Some("multiroom:playlist_seen:pl1"),
            ),
            ("youtube:api_quota", None),
            ("youtube:tracks:backup", None),
            ("youtube:queue", None),
        ] {
            assert_eq!(migrated_key(old).as_deref(), new, "{old}");
        }
    }
}
