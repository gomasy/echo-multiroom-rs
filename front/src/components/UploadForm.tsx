import { useState } from "react";
import { uploadTrack } from "../api";
import { withBusy } from "../errors";
import { formatBytes } from "../format";
import { t } from "../i18n";
import type { Track } from "../types";

interface Props {
  onUploaded: (track: Track) => void;
  onUnauthorized: () => void;
  showToast: (msg: string) => void;
}

export function UploadForm({ onUploaded, onUnauthorized, showToast }: Props) {
  const [file, setFile] = useState<File | null>(null);
  const [title, setTitle] = useState("");
  const [channel, setChannel] = useState("");
  const [busy, setBusy] = useState(false);

  function submit(e: React.FormEvent) {
    e.preventDefault();
    if (!file || busy) return;
    void withBusy(setBusy, showToast, async () => {
      const track = await uploadTrack(file, title.trim(), channel.trim(), onUnauthorized);
      setFile(null);
      onUploaded(track);
    });
  }

  if (!file) {
    return (
      <label className="upload-pick">
        {t("upload.pick")}
        <input
          type="file"
          accept="audio/*,.m4a,.mp3,.flac,.wav,.ogg,.opus,.aac,.aiff,.mka,.webm,.mp4,.m4v,.mov,.mkv"
          onChange={(e) => {
            setFile(e.target.files?.[0] ?? null);
            setTitle("");
            setChannel("");
          }}
        />
      </label>
    );
  }

  return (
    <form className="upload-form" onSubmit={submit}>
      <div className="upload-file">
        {file.name} ({formatBytes(file.size)})
      </div>
      <input
        className="input"
        placeholder={t("upload.title")}
        aria-label={t("upload.title")}
        maxLength={200}
        value={title}
        disabled={busy}
        autoFocus
        onChange={(e) => setTitle(e.target.value)}
      />
      <input
        className="input"
        placeholder={t("upload.channel")}
        aria-label={t("upload.channel")}
        maxLength={200}
        value={channel}
        disabled={busy}
        onChange={(e) => setChannel(e.target.value)}
      />
      <div className="upload-actions">
        <button
          type="button"
          className="btn btn-outline btn-sm"
          disabled={busy}
          onClick={() => setFile(null)}
        >
          {t("common.cancel")}
        </button>
        <button type="submit" className="btn btn-sm" disabled={busy}>
          {busy ? <><span className="spinner" />{t("upload.sending")}</> : t("upload.submit")}
        </button>
      </div>
    </form>
  );
}
