(function attachPolicy(root) {
  function parseHttpUrl(rawUrl) {
    try {
      const url = new URL(rawUrl);
      return ["http:", "https:"].includes(url.protocol) ? url : null;
    } catch {
      return null;
    }
  }

  function normalizeOrigin(rawUrl) {
    return parseHttpUrl(rawUrl)?.origin ?? null;
  }

  function isExcluded(rawUrl, excludedOrigins) {
    const origin = normalizeOrigin(rawUrl);
    return origin === null || excludedOrigins.includes(origin);
  }

  function redactUrl(rawUrl) {
    const url = parseHttpUrl(rawUrl);
    if (!url) return "<unsupported-url>";
    url.username = "";
    url.password = "";
    url.search = "";
    url.hash = "";
    return url.toString();
  }

  // One safe leaf piece: the host's rules (no path or control characters, no
  // bidi overrides, no trailing dot or space) with a character cap that keeps
  // the whole name far under the host's 240-byte limit.
  const UNSAFE_TEXT = new RegExp(
    "[<>:\"/\\\\|?*\u0000-\u001f\u007f-\u009f\u200b-\u200f\u2028-\u202e\u2066-\u2069\ufeff]",
    "g",
  );

  const RESERVED_STEM = /^(con|prn|aux|nul|conin\$|conout\$|(com|lpt)[1-9¹²³])$/i;
  const MAX_FILENAME_BYTES = 240;

  function utf8CharBytes(ch) {
    const code = ch.codePointAt(0) ?? 0;
    if (code <= 0x7f) return 1;
    if (code <= 0x7ff) return 2;
    if (code <= 0xffff) return 3;
    return 4;
  }

  function utf8ByteLength(text) {
    let total = 0;
    for (const ch of text) total += utf8CharBytes(ch);
    return total;
  }

  function truncateUtf8(text, maxBytes) {
    if (utf8ByteLength(text) <= maxBytes) return text;
    let out = "";
    let used = 0;
    for (const ch of text) {
      const size = utf8CharBytes(ch);
      if (used + size > maxBytes) break;
      out += ch;
      used += size;
    }
    return out;
  }

  function stripTrailingDotsAndSpace(text) {
    return text.replace(/[\s.]+$/u, "").trim();
  }

  function sanitizeFilename(raw, fallback = "download.bin") {
    let safe = stripTrailingDotsAndSpace(String(raw ?? "").replace(UNSAFE_TEXT, "_"));
    if (!safe || safe === "." || safe === "..") return fallback;
    if (RESERVED_STEM.test(safe.split(".")[0].trimEnd())) safe = `_${safe}`;
    if (utf8ByteLength(safe) > MAX_FILENAME_BYTES) {
      const dot = safe.lastIndexOf(".");
      if (dot > 0 && dot < safe.length - 1) {
        const ext = safe.slice(dot);
        const extBytes = utf8ByteLength(ext);
        if (extBytes < MAX_FILENAME_BYTES - 1) {
          const stem = stripTrailingDotsAndSpace(truncateUtf8(safe.slice(0, dot), MAX_FILENAME_BYTES - extBytes));
          safe = stem ? `${stem}${ext}` : truncateUtf8(safe, MAX_FILENAME_BYTES);
        } else {
          safe = truncateUtf8(safe, MAX_FILENAME_BYTES);
        }
      } else {
        safe = truncateUtf8(safe, MAX_FILENAME_BYTES);
      }
      safe = stripTrailingDotsAndSpace(safe);
    }
    if (!safe || safe === "." || safe === "..") return fallback;
    if (RESERVED_STEM.test(safe.split(".")[0].trimEnd())) {
      safe = `_${truncateUtf8(safe, MAX_FILENAME_BYTES - 1)}`;
      safe = stripTrailingDotsAndSpace(safe);
    }
    if (!safe || safe === "." || safe === "..") return fallback;
    return safe;
  }

  const QUERY_FORMAT_EXTENSIONS = new Set([
    "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "bmp", "ico", "tif", "tiff",
    "mp4", "webm", "mkv", "mov", "mp3", "m4a", "ogg", "wav", "flac",
    "pdf", "zip", "gz", "tar", "7z", "txt", "json", "xml", "csv", "html", "md",
  ]);

  function suggestedFilename(rawUrl) {
    const url = parseHttpUrl(rawUrl);
    const candidate = url?.pathname.split("/").filter(Boolean).at(-1) ?? "download.bin";
    let decoded = candidate;
    try {
      decoded = decodeURIComponent(candidate);
    } catch {
      // Keep the encoded segment when it is not valid percent-encoding.
    }
    let name = sanitizeFilename(decoded, "download.bin");
    if (url && !/[^.]\.[A-Za-z0-9]{1,10}$/.test(name)) {
      const hint = (url.searchParams.get("format") ?? url.searchParams.get("fm") ?? "").trim().toLowerCase();
      if (QUERY_FORMAT_EXTENSIONS.has(hint)) {
        name = sanitizeFilename(`${name}.${hint}`, "download.bin");
      }
    }
    return name;
  }

  // Some Instagram photo URLs end in .png even when the CDN returns a JPEG.
  // Only substitute known image suffixes, never arbitrary server-provided text.
  function photoFilename(name, bytes) {
    const ascii = (offset, text) => [...text].every((ch, i) => bytes[offset + i] === ch.charCodeAt(0));
    let type;
    if (ascii(0, "\xff\xd8\xff")) type = "jpg";
    else if (ascii(0, "\x89PNG\r\n\x1a\n")) type = "png";
    else if (ascii(0, "RIFF") && ascii(8, "WEBP")) type = "webp";
    else if (ascii(0, "GIF87a") || ascii(0, "GIF89a")) type = "gif";
    else if (ascii(4, "ftypavif") || ascii(4, "ftypavis")) type = "avif";
    if (!type || (type === "jpg" && /\.jpe?g$/i.test(name))) return name;
    return sanitizeFilename(name.replace(/\.(?:jpe?g|png|gif|webp|avif)$/i, "." + type), name);
  }

  function cleanPiece(text, maxChars) {
    const cleaned = String(text ?? "").replace(UNSAFE_TEXT, " ").replace(/\s+/g, " ").trim();
    return Array.from(cleaned).slice(0, maxChars).join("").replace(/^[. ]+|[. ]+$/g, "");
  }

  // A page send saves HTML, so a name without an extension (a profile or chat
  // URL's last segment) gets one: the tab title, else "<host>-<segment>".
  // A name that already has an extension is kept as the URL gives it.
  function pageFilename(rawUrl, title) {
    const base = suggestedFilename(rawUrl);
    const url = parseHttpUrl(rawUrl);
    const segments = url ? url.pathname.split("/").filter(Boolean) : [];
    if (segments.length > 0 && /[^.]\.[A-Za-z0-9]{1,10}$/.test(base)) {
      return sanitizeFilename(base, "page.html");
    }
    let stem = cleanPiece(title, 50);
    if (!stem) {
      stem = [cleanPiece(url?.hostname, 60), cleanPiece(base === "download.bin" ? "" : base, 40)]
        .filter(Boolean)
        .join("-");
    }
    if (!stem) stem = "page";
    if (RESERVED_STEM.test(stem.split(".")[0].trimEnd())) stem = `_${stem}`;
    return sanitizeFilename(`${stem}.html`, "page.html");
  }

  const MAX_COOKIES = 256;

  // Mirrors `crates/fetchpath-browser-inbox/src/lib.rs` cookie_line() scope
  // checks so one mismatched or oversized browser cookie cannot reject a whole
  // download capture.
  function filterCookiesForUrl(rawCookies, rawUrl) {
    const url = rawUrl instanceof URL ? rawUrl : parseHttpUrl(rawUrl);
    if (!url || !Array.isArray(rawCookies)) return [];
    const host = url.hostname.toLowerCase();
    const requestPath = url.pathname || "/";
    const isHttps = url.protocol === "https:";
    const valid = [];
    for (const cookie of rawCookies) {
      if (!cookie?.name || typeof cookie.name !== "string") continue;
      if (typeof cookie.value !== "string" || typeof cookie.domain !== "string" || typeof cookie.path !== "string") continue;
      if (!cookie.path.startsWith("/")) continue;
      if (cookie.secure && !isHttps) continue;
      let badPart = false;
      for (const part of [cookie.name, cookie.value, cookie.domain, cookie.path]) {
        if (utf8ByteLength(part) > 4096 || /[\t\r\n\0]/.test(part)) {
          badPart = true;
          break;
        }
      }
      if (badPart) continue;
      const domain = cookie.domain.replace(/^\.+/, "").toLowerCase();
      if (!domain) continue;
      const hostOnly = Boolean(cookie.hostOnly);
      const domainMatches = host === domain || (!hostOnly && host.endsWith(`.${domain}`));
      const pathMatches =
        requestPath === cookie.path ||
        (requestPath.startsWith(cookie.path) &&
          (cookie.path.endsWith("/") || requestPath[cookie.path.length] === "/"));
      if (!domainMatches || !pathMatches) continue;
      valid.push({ cookie, pathLen: cookie.path.length, hostOnly, domainLen: domain.length });
    }
    if (valid.length > MAX_COOKIES) {
      valid.sort((a, b) => b.pathLen - a.pathLen || Number(b.hostOnly) - Number(a.hostOnly) || b.domainLen - a.domainLen);
      valid.length = MAX_COOKIES;
    }
    return valid.map((entry) => entry.cookie);
  }

  // A page chooses the addresses of its links, images and videos, so a send
  // from another site carries only the cookies the browser itself would attach:
  // no Strict cookie for a link, and only SameSite=None for embedded content.
  // Without a public suffix list, only the same host or a subdomain of the page
  // counts as the same site; siblings are treated as another site.
  function filterCookiesForPage(cookies, url, pageUrl, embedded) {
    const page = parseHttpUrl(pageUrl ?? "");
    const sameSite =
      page !== null &&
      page.protocol === url.protocol &&
      (url.hostname === page.hostname || url.hostname.endsWith(`.${page.hostname}`));
    if (sameSite) return cookies;
    return cookies.filter((cookie) =>
      embedded ? cookie.sameSite === "no_restriction" : cookie.sameSite !== "strict",
    );
  }

  // Only copy publication identifiers. Share tokens, tracking and media
  // signatures must never become part of a copied post link.
  function socialPost(raw) {
    const url = parseHttpUrl(raw);
    if (!url || url.protocol !== "https:" || url.port || url.username || url.password) return null;
    const host = url.hostname.replace(/^(www|m|mobile)\./, "");
    const path = url.pathname;
    const query = url.searchParams;
    const clean = new URL(path, url.origin);
    let site;
    if (host === "instagram.com" && /^\/(?:[\w.]+\/)?(?:p|reels?|tv)\/[\w-]+\/?$/.test(path)) {
      site = "Instagram";
      const slide = query.get("img_index");
      if (/^[1-9]\d?$/.test(slide ?? "")) clean.searchParams.set("img_index", slide);
    } else if (["x.com", "twitter.com"].includes(host) && /^\/(?:\w+|i\/web)\/status\/\d+(?:\/(?:photo|video)\/\d+)?\/?$/.test(path)) {
      site = "X";
    } else if (host === "facebook.com") {
      site = "Facebook";
      const key = /^\/photo(?:\.php|\/)?$/.test(path) ? "fbid"
        : /^\/watch\/?$/.test(path) ? "v" : /^\/(?:story|permalink)\.php$/.test(path) ? "story_fbid" : null;
      if (key) {
        if (!/^[\da-zA-Z]+$/.test(query.get(key) ?? "")) return null;
        clean.searchParams.set(key, query.get(key));
        if (key === "story_fbid" && /^\d+$/.test(query.get("id") ?? "")) clean.searchParams.set("id", query.get("id"));
      } else if (!/^\/(?:(?:groups\/)?[\w.-]+\/(?:posts|videos|permalink)|reel|share\/[prv])\/[\w-]+\/?$/.test(path)) return null;
    } else if (["youtube.com", "music.youtube.com", "youtu.be"].includes(host)) {
      site = "YouTube";
      if (host === "youtu.be") {
        if (!/^\/[\w-]+\/?$/.test(path)) return null;
      } else if (path === "/watch" && /^[\w-]+$/.test(query.get("v") ?? "")) {
        clean.searchParams.set("v", query.get("v"));
      } else if (!/^\/(?:shorts|live|embed)\/[\w-]+\/?$/.test(path)) return null;
    } else if (host === "tiktok.com" && /^\/@[\w.]+\/(?:video|photo)\/\d+\/?$/.test(path)) {
      site = "TikTok";
    } else return null;
    return { site, link: clean.href };
  }

  // The DOM is untrusted. Only offer recognizable files on the platform's
  // media hosts. Never replay stream manifests, byte slices or blob URLs.
  function postFile(site, kind, raw) {
    const url = parseHttpUrl(raw);
    if (!url || url.protocol !== "https:" || url.username || url.password || url.port || raw.length > 8192) return false;
    const host = url.hostname;
    const path = url.pathname;
    if (site === "Instagram" || site === "Facebook") {
      if (!/\.(?:cdninstagram\.com|fbcdn\.net)$/.test(host) || /\/(?:p|s)\d+x\d+\/|\/t51\.2885-19\//i.test(path)) return false;
    } else if (site === "X") {
      if (kind === "image") return host === "pbs.twimg.com" && path.startsWith("/media/") &&
        /\.(?:jpe?g|png|webp|avif)$/i.test(suggestedFilename(raw));
      if (host !== "video.twimg.com") return false;
    } else if (site === "TikTok") {
      if (!/\.(?:tiktokcdn\.com|tiktokcdn-us\.com)$/.test(host)) return false;
    } else return false;
    if (kind === "image") return /\.(?:jpe?g|png|webp|avif|gif)$/i.test(path);
    return kind === "video" && /\.(?:mp4|webm|mov)$/i.test(path) &&
      !Array.from(url.searchParams.keys()).some((key) => /^(?:bytestart|byteend|range|start|end)$/i.test(key));
  }

  root.FetchpathPolicy = {
    socialPost,
    postFile,
    parseHttpUrl,
    normalizeOrigin,
    isExcluded,
    redactUrl,
    sanitizeFilename,
    suggestedFilename,
    photoFilename,
    pageFilename,
    filterCookiesForUrl,
    filterCookiesForPage,
  };
})(globalThis);
