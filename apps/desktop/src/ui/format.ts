import type { JobSnapshot, JobState } from "../engine/types";

export type QueueFilter = "all" | "active" | "paused" | "scheduled" | "completed" | "failed";

export function joinPath(directory: string | null, name: string): string {
  if (!directory) return name;
  const separator = directory.includes("/") && !directory.includes("\\") ? "/" : "\\";
  return directory.endsWith(separator) ? `${directory}${name}` : `${directory}${separator}${name}`;
}

export function siblingDestination(base: string, name: string): string {
  const separatorIndex = Math.max(base.lastIndexOf("\\"), base.lastIndexOf("/"));
  return separatorIndex < 0 ? name : `${base.slice(0, separatorIndex + 1)}${name}`;
}

export function uniqueDestination(destination: string, used: Set<string>): string {
  if (!used.has(destination.toLocaleLowerCase())) return destination;
  const dot = destination.lastIndexOf(".");
  const separator = Math.max(destination.lastIndexOf("/"), destination.lastIndexOf("\\"));
  const hasExtension = dot > separator;
  const stem = hasExtension ? destination.slice(0, dot) : destination;
  const extension = hasExtension ? destination.slice(dot) : "";
  let index = 2;
  while (used.has(`${stem} (${index})${extension}`.toLocaleLowerCase())) index += 1;
  return `${stem} (${index})${extension}`;
}

export function matchesFilter(job: JobSnapshot, filter: QueueFilter): boolean {
  if (filter === "all") return true;
  if (filter === "active") return isActive(job.state);
  if (filter === "paused") return job.state === "paused";
  // A download held for disk space needs the person (free space, or the limit), so it is filed there.
  if (filter === "scheduled") return (job.state === "scheduled" || job.state === "queued") && !job.waitingForSpace;
  if (filter === "completed") return job.state === "completed";
  if (isWaitingForSpace(job)) return true;
  return job.state === "failed" || job.state === "needs_source" || job.state === "awaiting_approval";
}

/** Who asks and why, in the words the terminal's card uses. */
export function approvalText(job: JobSnapshot): string {
  const who = job.agent ? `The agent ${job.agent}` : "An agent";
  const why = job.approvalReasons.map((reason) => ({
    ask_mode: "this agent is set to ask before every download",
    outside_granted_folders: "it would save outside the folders you let it use",
    size_limit: "it passed the size you let it download and stopped",
    rate_limit: "it asked for more downloads this hour than you allow",
    peer_discovery: "it would contact peers and discovery services",
    peer_upload: "it would upload pieces to peers",
    unknown: "it asked for something its access does not cover",
  })[reason]);
  return why.length
    ? `${who} asks to download this: ${why.join("; ")}.`
    : `${who} asks to download this.`;
}

export function matchesSearch(job: JobSnapshot, query: string): boolean {
  if (!query) return true;
  return [job.source, job.destination, filename(job.destination), job.error, job.qualityLabel, job.agent]
    .filter((value): value is string => Boolean(value))
    .some((value) => value.toLocaleLowerCase().includes(query));
}

export function isActive(state: JobState): boolean {
  return state === "running" || state === "cancelling";
}

function isWaitingForSpace(job: JobSnapshot): boolean {
  return !!job.waitingForSpace && (job.state === "queued" || job.state === "scheduled");
}

/** Why a download waits for disk space and what to do about it. */
export function waitingForSpaceText(job: JobSnapshot): string | null {
  return isWaitingForSpace(job)
    ? "Waiting for disk space. Free some space, or change the limit in Settings. It starts by itself."
    : null;
}

/** The state word, or why a queued download has not started. */
export function jobLabel(job: JobSnapshot): string {
  if (isWaitingForSpace(job)) {
    return "Waiting for disk space";
  }
  return stateLabel(job.state);
}

export function stateLabel(state: JobState): string {
  return {
    scheduled: "Scheduled",
    queued: "Queued",
    running: "Downloading",
    paused: "Paused",
    cancelling: "Cancelling",
    completed: "Complete",
    cancelled: "Cancelled",
    failed: "Needs attention",
    needs_source: "Link needed",
    awaiting_approval: "Waiting for approval",
  }[state];
}

export function friendlyError(job: JobSnapshot): string {
  if (job.action === "choose_new_path") return "A file already exists there. Choose a different destination to continue.";
  if (job.action === "edit_link") {
    const status = job.error?.match(/HTTP status (\d{3})/)?.[1];
    if (status) {
      const reason = status === "404" || status === "410" ? "says this file isn't there" : status === "401" || status === "403" ? "refused access" : "refused this link";
      return `The website ${reason} (HTTP ${status}). Check the link, or paste a fresh one from the website.`;
    }
    return "This link needs attention. Paste a refreshed address to continue safely.";
  }
  if (job.action === "recapture") return "The protected browser context is unavailable. Send the link from your browser again.";
  // Media checks return fixed, redacted explanations. Keep the specific
  // reason visible even when several failures share a recovery action.
  if (job.kind === "media" && job.error) {
    const diagnostic = /^(?:media\.)?(?:auth_required|verification_required|attestation_required|rate_limited|runtime_required|format_unavailable):\s+(.+)$/.exec(job.error);
    if (diagnostic) return diagnostic[1];
  }
  if (job.action === "refresh_source") return "This media session expired or its qualities changed. Paste a refreshed source to retry.";
  if (job.action === "configure_media_tools") return "Video and audio need yt-dlp and ffmpeg. Set them up, then retry.";
  if (job.action === "check_checksum") {
    return job.error?.includes("checksum_unreadable")
      ? "The checksum saved with this download can't be read, so it won't be downloaded unchecked. Edit the checksum to continue."
      : "The downloaded file doesn't match the checksum you entered, so nothing was saved. Check the checksum, or retry if the download may have been damaged.";
  }
  if (job.error?.startsWith("storage.disk_full")) {
    return "The drive is full, so Fetchpath stopped and kept your progress. Free some space or choose a folder on another drive, then retry.";
  }
  return job.error ?? "The download stopped. Retry when the source is available.";
}

/** Both digests from an engine checksum-mismatch report, when there is one. */
export function checksumMismatch(job: JobSnapshot): { expected: string; received: string } | null {
  if (job.state !== "failed" || !job.error?.includes("checksum_mismatch")) return null;
  const expected = /expected sha256 ([0-9a-f]{64})/.exec(job.error)?.[1];
  const received = /(?:received|holds) ([0-9a-f]{64})/.exec(job.error)?.[1];
  return expected && received ? { expected, received } : null;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = units[0];
  for (let index = 1; index < units.length && value >= 1024; index += 1) {
    value /= 1024;
    unit = units[index];
  }
  return `${value.toFixed(value >= 10 ? 1 : 2)} ${unit}`;
}

/** Remaining time in words, coarse on purpose: a to-the-second estimate that
 *  swings around reads as less trustworthy than an honest rough one. */
export function formatDurationLong(seconds: number): string {
  if (seconds < 60) return `${Math.max(seconds, 1)} sec`;
  if (seconds < 3600) {
    const minutes = Math.round(seconds / 60);
    return minutes === 1 ? "1 min" : `${minutes} min`;
  }
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.round((seconds % 3600) / 60);
  return minutes ? `${hours} hr ${minutes} min` : `${hours} hr`;
}

const QUERY_FORMAT_EXTENSIONS = new Set([
  "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "bmp", "ico", "tif", "tiff",
  "mp4", "webm", "mkv", "mov", "mp3", "m4a", "ogg", "wav", "flac",
  "pdf", "zip", "gz", "tar", "7z", "txt", "json", "xml", "csv", "html", "md",
]);

const MIME_EXTENSIONS: Record<string, string> = {
  "image/png": "png",
  "image/jpeg": "jpg",
  "image/jpg": "jpg",
  "image/webp": "webp",
  "image/gif": "gif",
  "image/svg+xml": "svg",
  "image/avif": "avif",
  "image/bmp": "bmp",
  "image/x-icon": "ico",
  "image/vnd.microsoft.icon": "ico",
  "image/tiff": "tiff",
  "image/heic": "heic",
  "image/heif": "heif",
  "text/plain": "txt",
  "text/html": "html",
  "application/xhtml+xml": "html",
  "text/css": "css",
  "text/javascript": "js",
  "application/javascript": "js",
  "application/x-javascript": "js",
  "text/typescript": "ts",
  "application/typescript": "ts",
  "application/json": "json",
  "text/json": "json",
  "text/markdown": "md",
  "text/csv": "csv",
  "text/xml": "xml",
  "application/xml": "xml",
  "text/yaml": "yaml",
  "application/x-yaml": "yaml",
  "application/toml": "toml",
  "text/x-python": "py",
  "text/x-rust": "rs",
  "text/x-c": "c",
  "text/x-c++": "cpp",
  "text/x-shellscript": "sh",
  "application/x-sh": "sh",
  "application/pdf": "pdf",
  "application/zip": "zip",
  "application/gzip": "gz",
  "application/x-gzip": "gz",
  "application/x-tar": "tar",
  "application/x-7z-compressed": "7z",
  "application/x-rar-compressed": "rar",
  "application/vnd.rar": "rar",
  "application/x-xz": "xz",
  "application/zstd": "zst",
  "application/wasm": "wasm",
  "video/mp4": "mp4",
  "video/webm": "webm",
  "video/x-matroska": "mkv",
  "video/quicktime": "mov",
  "audio/mpeg": "mp3",
  "audio/mp4": "m4a",
  "audio/ogg": "ogg",
  "audio/wav": "wav",
  "audio/flac": "flac",
  "audio/webm": "webm",
};

const MIME_LABELS: Record<string, string> = {
  "image/png": "PNG image",
  "image/jpeg": "JPEG image",
  "image/jpg": "JPEG image",
  "image/webp": "WebP image",
  "image/gif": "GIF image",
  "image/svg+xml": "SVG image",
  "image/avif": "AVIF image",
  "image/bmp": "BMP image",
  "image/x-icon": "ICO icon",
  "image/vnd.microsoft.icon": "ICO icon",
  "image/tiff": "TIFF image",
  "image/heic": "HEIC image",
  "image/heif": "HEIF image",
  "text/plain": "Plain text",
  "text/html": "Web page (HTML)",
  "application/xhtml+xml": "Web page (XHTML)",
  "text/css": "CSS stylesheet",
  "text/javascript": "JavaScript",
  "application/javascript": "JavaScript",
  "application/x-javascript": "JavaScript",
  "text/typescript": "TypeScript",
  "application/typescript": "TypeScript",
  "application/json": "JSON",
  "text/json": "JSON",
  "text/markdown": "Markdown",
  "text/csv": "CSV table",
  "text/xml": "XML",
  "application/xml": "XML",
  "text/yaml": "YAML",
  "application/x-yaml": "YAML",
  "application/toml": "TOML",
  "text/x-python": "Python source",
  "text/x-rust": "Rust source",
  "text/x-c": "C source",
  "text/x-c++": "C++ source",
  "text/x-shellscript": "Shell script",
  "application/x-sh": "Shell script",
  "application/pdf": "PDF document",
  "application/zip": "ZIP archive",
  "application/gzip": "Gzip archive",
  "application/x-gzip": "Gzip archive",
  "application/x-tar": "TAR archive",
  "application/x-7z-compressed": "7z archive",
  "application/x-rar-compressed": "RAR archive",
  "application/vnd.rar": "RAR archive",
  "application/x-xz": "XZ archive",
  "application/zstd": "Zstd archive",
  "application/wasm": "WebAssembly",
  "application/octet-stream": "Binary file",
  "video/mp4": "MP4 video",
  "video/webm": "WebM video",
  "video/x-matroska": "MKV video",
  "video/quicktime": "MOV video",
  "audio/mpeg": "MP3 audio",
  "audio/mp4": "M4A audio",
  "audio/ogg": "OGG audio",
  "audio/wav": "WAV audio",
  "audio/flac": "FLAC audio",
};

export function describeContentType(contentType: string | null | undefined): string | null {
  if (!contentType) return null;
  const mediaType = contentType.split(";")[0]?.trim().toLowerCase() ?? "";
  if (!mediaType) return null;
  return MIME_LABELS[mediaType] ?? mediaType;
}

export function extensionFromContentType(contentType: string | null | undefined): string | null {
  if (!contentType) return null;
  const mediaType = contentType.split(";")[0]?.trim().toLowerCase() ?? "";
  return MIME_EXTENSIONS[mediaType] ?? null;
}

export function suggestedFilename(value: string): string {
  try {
    const parsed = new URL(value);
    const segments = parsed.pathname.split("/").filter(Boolean);
    const segment = segments[segments.length - 1];
    let name = sanitizeFilename(segment ? decodeURIComponent(segment) : "download.bin");
    if (!/[^.]\.[A-Za-z0-9]{1,10}$/.test(name)) {
      const hint = (parsed.searchParams.get("format") ?? parsed.searchParams.get("fm") ?? "").trim().toLowerCase();
      if (QUERY_FORMAT_EXTENSIONS.has(hint)) {
        name = sanitizeFilename(`${name}.${hint}`);
      }
    }
    return name;
  } catch {
    return "download.bin";
  }
}

export function resolveSuggestedFilename(
  url: string,
  serverFileName: string | null | undefined,
  contentType: string | null | undefined,
): string {
  const fromHeader = serverFileName?.trim() ? sanitizeFilename(serverFileName.trim()) : "";
  const base = fromHeader || suggestedFilename(url);
  if (/[^.]\.[A-Za-z0-9]{1,10}$/.test(base) && base !== "download.bin") {
    return base;
  }
  const ext = extensionFromContentType(contentType);
  if (!ext) return base;
  const stem = base === "download.bin" ? "download" : base;
  return sanitizeFilename(`${stem}.${ext}`);
}

export function formatDuration(seconds: number): string {
  const rounded = Math.max(0, Math.round(seconds));
  const minutes = Math.floor(rounded / 60);
  const remainder = rounded % 60;
  return `${minutes}:${String(remainder).padStart(2, "0")}`;
}

export function sanitizeFilename(value: string): string {
  const safe = value.replace(/[<>:"/\\|?*\u0000-\u001f]/g, "_").replace(/[. ]+$/g, "");
  return safe || "download.bin";
}

export function filename(path: string | null): string {
  const segments = path?.split(/[\\/]/).filter(Boolean) ?? [];
  return segments[segments.length - 1] ?? "";
}

export function redactedSource(url: string): string {
  const index = url.search(/[?#]/);
  return index < 0 ? url : `${url.slice(0, index)}?…`;
}

export type FileCategory = "video" | "audio" | "archive" | "image" | "doc" | "pkg" | "torrent" | "file";

const VIDEO_EXT = new Set(["mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv", "flv", "ts"]);
const AUDIO_EXT = new Set(["mp3", "flac", "wav", "m4a", "ogg", "opus", "aac", "wma"]);
const ARCHIVE_EXT = new Set(["zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab"]);
const IMAGE_EXT = new Set(["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "ico", "tif", "tiff", "heic", "heif"]);
const DOC_EXT = new Set([
  "pdf", "doc", "docx", "txt", "md", "epub", "mobi", "csv", "json", "xml", "xls", "xlsx", "ppt", "pptx",
  "html", "htm", "css", "js", "mjs", "cjs", "ts", "tsx", "jsx", "rs", "py", "go", "java", "c", "cc", "cpp",
  "h", "hpp", "cs", "rb", "php", "sh", "ps1", "bat", "sql", "yaml", "yml", "toml", "ini", "cfg", "conf",
  "log", "diff", "patch",
]);
const PKG_EXT = new Set(["exe", "msi", "msix", "appx", "iso", "img", "dmg", "deb", "rpm", "apk", "aab", "pkg", "jar"]);

/** Semantic file-type category and icon id for a download row or details header. */
export function fileKindMeta(job: Pick<JobSnapshot, "kind" | "destination" | "qualityLabel">): {
  category: FileCategory;
  icon: string;
} {
  if (job.kind === "torrent") return { category: "torrent", icon: "i-torrent" };
  const name = filename(job.destination);
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
  if (job.kind === "media") {
    if (AUDIO_EXT.has(ext) || /audio/i.test(job.qualityLabel ?? "")) return { category: "audio", icon: "i-audio" };
    return { category: "video", icon: "i-video" };
  }
  if (VIDEO_EXT.has(ext)) return { category: "video", icon: "i-video" };
  if (AUDIO_EXT.has(ext)) return { category: "audio", icon: "i-audio" };
  if (ARCHIVE_EXT.has(ext)) return { category: "archive", icon: "i-archive" };
  if (IMAGE_EXT.has(ext)) return { category: "image", icon: "i-image" };
  if (DOC_EXT.has(ext)) return { category: "doc", icon: "i-doc" };
  if (PKG_EXT.has(ext)) return { category: "pkg", icon: "i-pkg" };
  return { category: "file", icon: "i-file" };
}

/** Short host name for quick scanning, falling back to the raw source string. */
export function sourceHost(source: string): string {
  try {
    const parsed = new URL(source);
    return parsed.hostname.replace(/^www\./, "") || source;
  } catch {
    return source;
  }
}

export interface SpeedSample {
  at: number;
  bytesPerSecond: number;
}

export interface SpeedStats {
  peak: number;
  mean: number;
  median: number;
  latest: number;
}

/** Computes peak, arithmetic mean, and median speed from observed non-negative samples. */
export function computeSpeedStats(samples: readonly SpeedSample[]): SpeedStats {
  if (!samples.length) return { peak: 0, mean: 0, median: 0, latest: 0 };
  const active = samples.filter((s) => s.bytesPerSecond > 0);
  const pool = active.length ? active : samples;
  let peak = 0;
  let sum = 0;
  const values: number[] = [];
  for (const s of pool) {
    if (s.bytesPerSecond > peak) peak = s.bytesPerSecond;
    sum += s.bytesPerSecond;
    values.push(s.bytesPerSecond);
  }
  values.sort((a, b) => a - b);
  const mid = Math.floor(values.length / 2);
  const median = values.length % 2 === 1 ? values[mid] : Math.round((values[mid - 1] + values[mid]) / 2);
  return {
    peak,
    mean: Math.round(sum / values.length),
    median,
    latest: samples[samples.length - 1].bytesPerSecond,
  };
}
