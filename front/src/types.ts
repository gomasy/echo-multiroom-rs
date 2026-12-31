export interface Track {
  id: string;
  title: string;
  thumbnail?: string;
  duration?: number;
  channel?: string;
  is_live?: boolean;
  /** Added without downloading; playback relays from its site (never with is_live) */
  streamed?: boolean;
  /** Scheduled start (Unix secs) while the stream is upcoming */
  scheduled_start?: number;
  /** Registered but its cached audio is gone; absent when fine. */
  file_missing?: boolean;
}

export interface CacheStatus {
  /** Orphans included */
  total_bytes: number;
  file_count: number;
  /** Largest first */
  orphans: { id: string; bytes: number }[];
  missing: Track[];
}

export interface Device {
  device_id: string;
  name: string;
  status: "idle" | "playing" | "paused" | "stopped" | "queued" | "error";
  current_track?: Track;
  /** Milliseconds */
  position_ms?: number;
  /** UNIX seconds */
  last_update?: number;
  queue?: QueueItem[];
}

export interface QueueItem extends Track {
  /** Unique within the queue */
  entry: string;
}

export interface TracksPage {
  tracks: Track[];
  total: number;
  page: number;
  per_page: number;
  /** See WSInitMessage.tracks_rev */
  rev: number;
}

export interface Playlist {
  id: string;
  name: string;
  /** UNIX seconds */
  created_at?: number;
  count: number;
  /** Only present on a syncable playlist */
  source?: string;
}

export type PlaybackMode = "loop" | "repeat_one" | "shuffle" | "off";

export interface DownloadProgress {
  /** Not always the video ID */
  id: string;
  kind: "video" | "playlist";
  /** The video or playlist ID until metadata is fetched */
  title: string;
  status: "metadata" | "downloading" | "processing" | "error";
  /** 0–100 */
  percent: number;
  error?: string;
  /** UNIX seconds */
  started_at: number;
}

export interface WSInitMessage {
  type: "init";
  version?: string;
  devices: Record<string, Device>;
  playback_mode?: PlaybackMode;
  downloads?: DownloadProgress[];
  playlists?: Playlist[];
  /** null means full library */
  active_playlist?: string | null;
  /** UNIX seconds, null if not set */
  sleep_timer?: number | null;
  /** Equal to a fetched page's rev means that page is current */
  tracks_rev?: number;
}

export interface WSDeviceUpdateMessage {
  type: "device_update";
  devices: Record<string, Device>;
}

export interface WSTracksUpdateMessage {
  type: "tracks_update";
}

export interface WSPlaybackModeUpdateMessage {
  type: "playback_mode_update";
  mode: PlaybackMode;
}

export interface WSExtractAudioResultMessage {
  type: "extract_audio_result";
  track: Track;
}

export interface WSExtractAudioErrorMessage {
  type: "extract_audio_error";
  error: string;
}

export interface WSExtractAudioCancelledMessage {
  type: "extract_audio_cancelled";
}

export interface WSDownloadsUpdateMessage {
  type: "downloads_update";
  downloads: DownloadProgress[];
}

export interface WSPlaylistsUpdateMessage {
  type: "playlists_update";
  playlists: Playlist[];
}

export interface WSActivePlaylistUpdateMessage {
  type: "active_playlist_update";
  /** null means full library */
  playlist: string | null;
}

export interface WSSleepTimerUpdateMessage {
  type: "sleep_timer_update";
  /** UNIX seconds, null if cancelled or expired */
  expires_at: number | null;
}

/** The import itself runs in the background */
export interface WSPlaylistImportResultMessage {
  type: "playlist_import_result";
  name: string;
  total: number;
}

export type WSMessage =
  | WSInitMessage
  | WSDeviceUpdateMessage
  | WSTracksUpdateMessage
  | WSPlaybackModeUpdateMessage
  | WSExtractAudioResultMessage
  | WSExtractAudioErrorMessage
  | WSExtractAudioCancelledMessage
  | WSDownloadsUpdateMessage
  | WSPlaylistsUpdateMessage
  | WSActivePlaylistUpdateMessage
  | WSSleepTimerUpdateMessage
  | WSPlaylistImportResultMessage;
