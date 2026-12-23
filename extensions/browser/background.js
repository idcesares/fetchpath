if (typeof importScripts === "function" && !globalThis.FetchpathPolicy) {
  importScripts("policy.js");
}

const browserApi = globalThis.browser ?? globalThis.chrome;
const policy = globalThis.FetchpathPolicy;
const HOST_NAME = "com.fetchpath.browser";
const SCHEMA_VERSION = 1;
const MENU_SEND_LINK = "fetchpath-send-link";
const MENU_SEND_IMAGE = "fetchpath-send-image";
const MENU_SEND_PAGE = "fetchpath-send-page";
const MENU_SEND_MEDIA = "fetchpath-send-media";
const PENDING_TTL_MS = 120000;
const AUTO_CAPTURE_PERMISSIONS = {
  permissions: ["downloads"],
};

async function readState() {
  const state = await browserApi.storage.local.get(["excludedOrigins", "events", "autoCapture"]);
  return {
    excludedOrigins: Array.isArray(state.excludedOrigins) ? state.excludedOrigins : [],
    events: Array.isArray(state.events) ? state.events : [],
    autoCapture: state.autoCapture === true,
  };
}

async function recordEvent(event) {
  const state = await readState();
  state.events.push({ ...event, observedAt: Date.now() });
  await browserApi.storage.local.set({ events: state.events.slice(-100) });
}

async function setOriginExcluded(rawUrl, excluded) {
  const origin = policy.normalizeOrigin(rawUrl);
  if (!origin) return false;
  const state = await readState();
  const next = new Set(state.excludedOrigins);
  if (excluded) next.add(origin);
  else next.delete(origin);
  await browserApi.storage.local.set({ excludedOrigins: [...next].sort() });
  await setBadge(excluded ? "—" : "✓", excluded ? "#6b7280" : "#19745f");
  return true;
}

async function setAutoCapture(enabled) {
  const value = Boolean(enabled);
  await browserApi.storage.local.set({ autoCapture: value });
  if (value) {
    await watchDownloads();
  } else if (typeof browserApi.permissions?.remove === "function") {
    // Revoke the optional downloads permission when automatic capture is turned off.
    await browserApi.permissions.remove(AUTO_CAPTURE_PERMISSIONS).catch(() => false);
  }
  return { autoCapture: value };
}

function originPattern(url) {
  return `${url.protocol}//${url.hostname}/*`;
}

/**
 * Checks whether the extension has cookie access for this site.
 * Access is granted at install but the browser can withhold it. Never prompts:
 * manual sends then work immediately without cookies, and automatic
 * capture leaves ungranted sites to the browser.
 */
async function hasOriginPermission(url) {
  return Boolean(await browserApi.permissions.contains({ origins: [originPattern(url)] }).catch(() => false));
}

async function setBadge(text, color) {
  if (!browserApi.action) return;
  await browserApi.action.setBadgeBackgroundColor({ color });
  await browserApi.action.setBadgeText({ text });
  setTimeout(() => void browserApi.action.setBadgeText({ text: "" }), 2500);
}

// The host answers within about 3 s even while it starts the engine. A host
// that never answers must not leave a cancelled browser download unrecovered.
const HOST_TIMEOUT_MS = 10000;

function sendToHost(message) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("native host timed out")), HOST_TIMEOUT_MS);
  });
  return Promise.race([browserApi.runtime.sendNativeMessage(HOST_NAME, message), timeout]).finally(() =>
    clearTimeout(timer),
  );
}

/** Asks the Fetchpath host whether it is installed and answering. */
async function probe() {
  const request = { type: "probe", schema_version: SCHEMA_VERSION };
  const label = browserApi.runtime.getManifest?.().version_name ?? "";
  const revision = / [+] ([0-9a-f]{16})$/.exec(label)?.[1];
  const agent = globalThis.navigator;
  const brands = agent?.userAgentData?.brands?.map(({ brand }) => brand);
  const family = brands
    ? brands.includes("Microsoft Edge") ? "Edge" : brands.includes("Google Chrome") ? "Chrome" : null
    : /Edg\//.test(agent?.userAgent) ? "Edge" : /Chrome\//.test(agent?.userAgent) ? "Chrome" : null;
  if (revision && family) {
    request.browser = family;
    request.revision = revision;
  }
  // The first native message after the worker wakes can fail once; a second try
  // tells a real absence from a hiccup.
  for (let attempt = 0; ; attempt += 1) {
    try {
      const response = await sendToHost(request);
      return { connected: response?.accepted === true, reason: response?.reason ?? null };
    } catch (error) {
      if (attempt >= 1) return { connected: false, reason: "native_host_unavailable" };
    }
  }
}

/** A blocked site blocks both what is sent from its pages and its own addresses. */
function anyExcluded(urls, state) {
  return urls.some((url) => policy.parseHttpUrl(url ?? "") && policy.isExcluded(url, state.excludedOrigins));
}

// Read only the image signature, on explicit sends to a known Instagram CDN.
// Do not follow redirects, request cookies, or trust a server-supplied filename.
async function photoName(url, name) {
  let reader;
  try {
    const response = await fetch(url, {
      headers: { Range: "bytes=0-15" }, redirect: "error", credentials: "omit",
      referrerPolicy: "no-referrer", cache: "no-store", signal: AbortSignal.timeout(3000),
    });
    reader = response.body?.getReader();
    if (!reader || ![200, 206].includes(response.status)) return name;
    if (response.status === 206 && !/^bytes 0-\d+\/(?:\d+|\*)$/i.test(response.headers.get("Content-Range") ?? "")) return name;
    const header = new Uint8Array(16);
    let size = 0;
    while (size < header.length) {
      const { done, value } = await reader.read();
      if (done) break;
      const part = value.subarray(0, header.length - size);
      header.set(part, size);
      size += part.length;
    }
    return policy.photoFilename(name, header.subarray(0, size));
  } catch {
    return name;
  } finally {
    if (reader) void reader.cancel().catch(() => {});
  }
}

async function sendLink(
  rawUrl,
  tab,
  { pageTitle, suggestedFilename, requireSitePermission = false, captureId, chosenBy, chosenIn,
    useSession = true, stillCurrent } = {},
) {
  const url = policy.parseHttpUrl(rawUrl);
  const state = await readState();
  if (!url) {
    await recordEvent({ accepted: false, reason: "unsupported_scheme", redactedUrl: "<unsupported-url>" });
    await setBadge("!", "#a33a2b");
    return { accepted: false, fallback: true, reason: "unsupported_scheme" };
  }
  if (anyExcluded([rawUrl, tab?.url, chosenIn], state)) {
    await recordEvent({ accepted: false, reason: "site_excluded", redactedUrl: policy.redactUrl(rawUrl) });
    await setBadge("—", "#6b7280");
    return { accepted: false, fallback: true, reason: "site_excluded" };
  }
  const hasSitePermission = await hasOriginPermission(url);
  if (requireSitePermission && !hasSitePermission) {
    await recordEvent({ accepted: false, reason: "site_permission_denied", redactedUrl: policy.redactUrl(rawUrl) });
    await setBadge("!", "#a33a2b");
    return { accepted: false, fallback: true, reason: "site_permission_denied" };
  }

  let cookies = [];
  // Media review accepts only a URL. Never collect an account session just
  // to discard it at that boundary.
  if (hasSitePermission && useSession && !policy.socialPost(rawUrl)) {
    const cookieUrl = new URL(url.href);
    cookieUrl.hash = "";
    const cookieQuery = { url: cookieUrl.href };
    if (typeof tab?.cookieStoreId === "string" && tab.cookieStoreId) {
      cookieQuery.storeId = tab.cookieStoreId;
    }
    const rawCookies = await browserApi.cookies.getAll(cookieQuery).catch(() => []);
    cookies = policy.filterCookiesForUrl(rawCookies, url);
    if (chosenBy) {
      cookies = policy.filterCookiesForPage(cookies, url, chosenIn, chosenBy === "embedded");
    }
  }
  let filename =
    typeof suggestedFilename === "string" && suggestedFilename.trim()
      ? policy.sanitizeFilename(suggestedFilename, policy.suggestedFilename(rawUrl))
      : pageTitle === undefined
        ? policy.suggestedFilename(rawUrl)
        : policy.pageFilename(rawUrl, pageTitle);
  if (hasSitePermission && chosenBy === "embedded" &&
      policy.socialPost(chosenIn)?.site === "Instagram" && policy.postFile("Instagram", "image", rawUrl)) {
    filename = await photoName(rawUrl, filename);
    if (anyExcluded([rawUrl, tab?.url, chosenIn], await readState())) return { reason: "site_excluded" };
    if (stillCurrent && !await stillCurrent()) return { reason: "post_changed" };
  }
  const request = {
    schema_version: SCHEMA_VERSION,
    type: "capture",
    capture_id: typeof captureId === "string" && captureId ? captureId : crypto.randomUUID(),
    method: "GET",
    url: rawUrl,
    suggested_filename: filename,
    referrer: policy.normalizeOrigin(tab?.url) === url.origin ? tab.url : null,
    cookies: cookies.map((cookie) => ({
      name: cookie.name,
      value: cookie.value,
      domain: cookie.domain,
      path: cookie.path,
      secure: cookie.secure,
      hostOnly: cookie.hostOnly,
      expirationDate: cookie.expirationDate ?? null,
    })),
    // Every path here starts with the person: a menu choice, the popup, or a
    // download they clicked after turning on automatic capture.
    user_initiated: true,
  };

  // Like probe(), the first native message after an MV3 service-worker wake can
  // fail once. Reusing the exact same capture_id makes one retry idempotent.
  let response;
  for (let attempt = 0; ; attempt += 1) {
    try {
      response = await sendToHost(request);
      break;
    } catch (error) {
      // A timeout is not "unavailable": the host may still have taken the
      // capture, so the hand-back can download the file twice rather than lose it.
      const timedOut = error?.message === "native host timed out";
      if (!timedOut && attempt < 1) continue;
      response = { accepted: false, reason: timedOut ? "native_host_timeout" : "native_host_unavailable" };
      await recordEvent({
        captureId: request.capture_id,
        accepted: false,
        fallback: true,
        reason: response.reason,
        redactedUrl: policy.redactUrl(rawUrl),
      });
      await setBadge("!", "#a33a2b");
      return response;
    }
  }

  await recordEvent({
    captureId: request.capture_id,
    accepted: response?.accepted === true,
    deduplicated: response?.deduplicated === true,
    fallback: response?.accepted !== true,
    reason: response?.reason ?? null,
    redactedUrl: policy.redactUrl(rawUrl),
    cookieCount: cookies.length,
  });
  await setBadge(response?.accepted === true ? "✓" : "!", response?.accepted === true ? "#19745f" : "#a33a2b");
  return response;
}

/* Automatic capture --------------------------------------------------------
   Off until the person turns it on in the popup, which also grants the
   downloads permission. When on, a download the
   browser starts is cancelled and handed to Fetchpath; if Fetchpath cannot take
   it, the browser download is started again, so nothing is ever lost. */

const HAND_BACK_TTL_MS = 30000;
const handingBackMemory = new Map();
let handingBackQueue = Promise.resolve();

function withHandingBackLock(fn) {
  const next = handingBackQueue.then(fn, fn);
  handingBackQueue = next.then(() => undefined, () => undefined);
  return next;
}

async function readHandingBack() {
  const now = Date.now();
  let entries = [];
  if (browserApi.storage?.session?.get) {
    try {
      const stored = await browserApi.storage.session.get("handingBack");
      if (Array.isArray(stored?.handingBack)) entries = stored.handingBack;
    } catch {
      // Fall back to in-memory map if session storage is unavailable.
    }
  }
  const map = new Map(handingBackMemory);
  for (const [k, at] of entries) {
    if (typeof k === "string" && typeof at === "number") map.set(k, at);
  }
  for (const [k, at] of map) {
    if (now - at > HAND_BACK_TTL_MS) map.delete(k);
  }
  return map;
}

async function writeHandingBack(map) {
  handingBackMemory.clear();
  for (const [k, at] of map) handingBackMemory.set(k, at);
  if (browserApi.storage?.session?.set) {
    try {
      await browserApi.storage.session.set({ handingBack: [...map.entries()] });
    } catch {
      // In-memory map remains authoritative for this worker lifetime.
    }
  }
}

function consumeHandingBack(urls) {
  return withHandingBackLock(async () => {
    const map = await readHandingBack();
    let matched = false;
    for (const candidate of urls) {
      if (candidate && map.delete(candidate)) matched = true;
    }
    if (matched) await writeHandingBack(map);
    return matched;
  });
}

function markHandingBack(urls, add) {
  return withHandingBackLock(async () => {
    const map = await readHandingBack();
    const now = Date.now();
    for (const candidate of urls) {
      if (!candidate) continue;
      if (add) map.set(candidate, now);
      else map.delete(candidate);
    }
    await writeHandingBack(map);
  });
}

async function onDownloadCreated(item) {
  const state = await readState();
  if (!state.autoCapture) return;
  if (item.method && String(item.method).toUpperCase() !== "GET") return;
  const rawUrl = item.finalUrl || item.url;
  const url = policy.parseHttpUrl(rawUrl);
  if (!url || item.state !== "in_progress") return;
  const candidates = [item.url, item.finalUrl].filter(Boolean);
  if (await consumeHandingBack(candidates)) return;
  if (anyExcluded([...candidates, item.referrer], state)) return;
  // Without cookie access Fetchpath could fail where the browser would not.
  if (!(await hasOriginPermission(url))) return;

  try {
    await browserApi.downloads.cancel(item.id);
  } catch (error) {
    return; // Not cancelled: the browser keeps the download.
  }
  await browserApi.downloads.erase({ id: item.id }).catch(() => {});
  let response;
  const leafName =
    typeof item.filename === "string" && item.filename.trim()
      ? item.filename.split(/[/\\]/).filter(Boolean).at(-1)
      : undefined;
  try {
    response = await sendLink(
      rawUrl,
      { url: item.referrer || null },
      { requireSitePermission: true, suggestedFilename: leafName },
    );
  } catch (error) {
    // Any failure after the cancel returns the download to the browser.
    response = { accepted: false, reason: "capture_failed" };
  }
  if (response?.accepted !== true) {
    await markHandingBack(candidates, true);
    try {
      await browserApi.downloads.download({ url: rawUrl });
    } catch {
      await markHandingBack(candidates, false);
    }
  }
}

let listeningForDownloads = false;
async function watchDownloads() {
  if (listeningForDownloads || !browserApi.downloads?.onCreated) return;
  listeningForDownloads = true;
  browserApi.downloads.onCreated.addListener((item) => void onDownloadCreated(item));
}

let menuSetupQueue = Promise.resolve();
function createMenus() {
  const run = async () => {
    await browserApi.contextMenus.removeAll();
    const ignoreLastError = () => void browserApi.runtime?.lastError;
    browserApi.contextMenus.create(
      { id: MENU_SEND_LINK, title: "Send link to Fetchpath", contexts: ["link"] },
      ignoreLastError,
    );
    browserApi.contextMenus.create(
      { id: MENU_SEND_IMAGE, title: "Send image to Fetchpath", contexts: ["image"] },
      ignoreLastError,
    );
    browserApi.contextMenus.create(
      { id: MENU_SEND_MEDIA, title: "Send this video to Fetchpath", contexts: ["video", "audio"] },
      ignoreLastError,
    );
    browserApi.contextMenus.create(
      { id: MENU_SEND_PAGE, title: "Send this page to Fetchpath", contexts: ["page", "selection"] },
      ignoreLastError,
    );
  };
  menuSetupQueue = menuSetupQueue.then(run, run);
  return menuSetupQueue;
}

let pendingActionQueue = Promise.resolve();

function withPendingLock(fn) {
  const next = pendingActionQueue.then(fn, fn);
  pendingActionQueue = next.then(() => undefined, () => undefined);
  return next;
}

function pendingStorage() {
  return browserApi.storage?.session ?? browserApi.storage.local;
}

function isFreshPending(entry) {
  if (!entry || typeof entry.at !== "number" || !Number.isFinite(entry.at)) return false;
  const age = Date.now() - entry.at;
  return age >= 0 && age <= PENDING_TTL_MS;
}

async function readPendingKey(key) {
  const primary = pendingStorage();
  const fromPrimary = await primary.get(key).catch(() => ({}));
  if (fromPrimary?.[key] !== undefined) return fromPrimary[key];
  if (primary !== browserApi.storage.local) {
    const fromLocal = await browserApi.storage.local.get(key).catch(() => ({}));
    if (fromLocal?.[key] !== undefined) return fromLocal[key];
  }
  return undefined;
}

async function clearPendingKey(key) {
  const primary = pendingStorage();
  await primary.remove(key).catch(() => {});
  if (primary !== browserApi.storage.local) {
    await browserApi.storage.local.remove(key).catch(() => {});
  }
}

async function sweepStalePending() {
  await withPendingLock(async () => {
    // Remove any legacy pendingSend left by an older extension version.
    await clearPendingKey("pendingSend");
    const value = await readPendingKey("pendingAutoCapture");
    if (value !== undefined && !isFreshPending(value)) {
      await clearPendingKey("pendingAutoCapture");
    }
  });
}

// MV3 context menus persist across service-worker wakes; recreating them at
// top level would wipe menus mid-interaction and race with onInstalled.
function initializeBrowser() {
  void createMenus();
  if (browserApi.runtime.getManifest?.().version_name) void probe();
}
browserApi.runtime.onInstalled.addListener(initializeBrowser);
browserApi.runtime.onStartup.addListener(initializeBrowser);
void sweepStalePending().catch(() => {});
void watchDownloads();

browserApi.contextMenus.onClicked.addListener((info, tab) => {
  // Inside a frame, the frame chose the address, not the page around it.
  const chosenIn = info.frameUrl || tab?.url;
  if (info.menuItemId === MENU_SEND_LINK && info.linkUrl) {
    void sendLink(info.linkUrl, tab, { chosenBy: "link", chosenIn }).catch(() => {});
  } else if (info.menuItemId === MENU_SEND_IMAGE || info.menuItemId === MENU_SEND_MEDIA) {
    // A video element's source is often a blob: stream the page builds; the
    // page itself is what Fetchpath's media engine understands.
    const post = policy.socialPost(tab?.url);
    const inspectVideo = info.menuItemId === MENU_SEND_MEDIA && post && !info.frameUrl &&
      !policy.postFile(post.site, "video", info.srcUrl ?? "");
    if (!inspectVideo && policy.parseHttpUrl(info.srcUrl ?? "")) {
      void sendLink(info.srcUrl, tab, { chosenBy: "embedded", chosenIn }).catch(() => {});
    } else if (tab?.url) {
      void sendLink(tab.url, tab).catch(() => {});
    }
  } else if (info.menuItemId === MENU_SEND_PAGE && tab?.url) {
    void sendLink(tab.url, tab, { pageTitle: tab.title ?? "" }).catch(() => {});
  }
});

async function autoCaptureGranted(permissions) {
  const grantedPerms = Array.isArray(permissions?.permissions) ? permissions.permissions : [];
  if (!grantedPerms.includes("downloads")) return false;
  return Boolean(await browserApi.permissions.contains(AUTO_CAPTURE_PERMISSIONS).catch(() => false));
}

// Turning on automatic capture opens a browser permission prompt that can close
// the popup before it finishes; complete enabling once the grant arrives.
browserApi.permissions.onAdded?.addListener(async (permissions) => {
  void watchDownloads();
  await withPendingLock(async () => {
    const pendingAutoCapture = await readPendingKey("pendingAutoCapture");
    if (pendingAutoCapture !== undefined) {
      if (!isFreshPending(pendingAutoCapture)) {
        await clearPendingKey("pendingAutoCapture");
      } else if (await autoCaptureGranted(permissions)) {
        await clearPendingKey("pendingAutoCapture");
        await setAutoCapture(true);
        await setBadge("✓", "#19745f");
      }
    }
  });
});

// Runs once in the top frame's isolated world. Never inspect the surrounding
// feed, comments in embedded posts, private application state or other tabs.
function readPostMedia(page, permalink, pickable) {
  if (location.href !== page) return [];
  globalThis.fetchpathCancelPick?.();
  const articles = 'article, [role="article"]';
  const expected = new URL(permalink);
  expected.searchParams.delete("img_index");
  function path(url) {
    if (/(^|\.)instagram\.com$/.test(url.hostname)) {
      return url.pathname.replace(/^\/[\w.]+\/(p|reels?|tv)\//, "/$1/").replace(/\/$/, "");
    }
    if (/(^|\.)(twitter|x)\.com$/.test(url.hostname)) return url.pathname.replace(/\/(photo|video)\/\d+\/?$|\/$/, "");
    return url.pathname.replace(/\/$/, "");
  }
  function matches(link) {
    if (link.origin !== expected.origin || path(link) !== path(expected)) return false;
    const query = new URL(link.href).searchParams;
    return [...expected.searchParams].every(([key, value]) => query.get(key) === value);
  }
  // Require a permalink on the publication timestamp or media. A text link
  // in another article's caption can point back to this same publication.
  const roots = new Set();
  const instagram = /(^|\.)instagram\.com$/.test(expected.hostname);
  // Standalone Instagram posts use sibling media and discussion columns
  // without an article. Walk out from the exact timestamp only as far as the
  // first shared wrapper, stopping before the recommendations grid.
  function instagramMedia(link) {
    const boundary = link.closest('[role="dialog"], main');
    if (!boundary || !link.querySelector("time")) return null;
    let discussion = link;
    for (let node = link.parentElement; node && node !== boundary; discussion = node, node = node.parentElement) {
      if (node.querySelector('a[href*="/p/"] img, a[href*="/reel/"] img')) return null;
      const column = discussion.previousElementSibling;
      if (!column || column.closest(articles) || column.querySelector('article, [role=article], time, [role=dialog]')) continue;
      const lists = [...column.querySelectorAll('[role="presentation"] ul')].filter((list) =>
        list.querySelector(':scope > li[style*="translateX"] img, :scope > li[style*="translateX"] video') &&
        !list.closest("a, aside, nav"));
      if (lists.length) return lists.length === 1 ? lists[0] : null;
      const media = [...column.querySelectorAll('div[role=button] img, video')].filter((element) =>
        !element.closest('a, li, header, aside, nav, article, [role=article]') && element.getBoundingClientRect().width >= 240);
      if (media.length) return media.length === 1 ? media[0] : null;
    }
    return null;
  }
  for (const link of document.querySelectorAll("a[href]")) {
    if (!matches(link) || !link.querySelector("time, img, video") || link.closest("blockquote, aside, nav") ||
        link.parentElement.closest("[role=link]")) continue;
    const article = link.closest(articles);
    if (article && !article.parentElement.closest(articles) &&
        link.closest('[role="dialog"]') === article.closest('[role="dialog"]')) roots.add(article);
    if (!article && instagram) {
      const media = instagramMedia(link);
      if (media && media.closest('[role="dialog"]') === link.closest('[role="dialog"]')) roots.add(media);
    }
  }
  const [root] = roots;
  if (roots.size !== 1) return [];
  function belongs(element) {
    const cell = element.closest("li");
    if (root.matches("ul") && (cell?.parentElement !== root || !/^translateX\(\d+(?:\.\d+)?px\)$/.test(cell.style.transform))) return false;
    return root.contains(element) &&
      element.closest(articles) === root.closest(articles) &&
      element.closest('[role="dialog"]') === root.closest('[role="dialog"]') &&
      (!instagram || !element.closest("a")) &&
      !element.closest("header, nav, aside, [role=banner]");
  }
  function hitMedia(x, y) {
    const [top, under] = document.elementsFromPoint(x, y);
    if (!top || top.matches("img, video")) return top;
    // Instagram can place an empty transparent sibling on top of the photo.
    // Never reach through arbitrary controls, content or opaque layers.
    const wrapped = instagram && under?.matches("img") && under.parentElement.childElementCount === 1 &&
      under.parentElement.parentElement === top.parentElement;
    const control = top.closest("[role=button]");
    if (!under?.matches("img, video") || (!wrapped && top.parentElement !== under.parentElement) || !top.matches("div:empty, span:empty") ||
        top.closest("a,button") || (control && (!wrapped || control !== top.parentElement || control.parentElement.closest("[role=button]"))) ||
        !(belongs(top) || (wrapped && root === under))) return null;
    const style = getComputedStyle(top);
    if (style.backgroundImage !== "none" || style.backgroundColor !== "rgba(0, 0, 0, 0)" ||
        style.boxShadow !== "none" || style.backdropFilter !== "none" || style.filter !== "none" ||
        style.borderImageSource !== "none" || ["Top", "Bottom", "Right", "Left"].some((side) => style["border" + side + "Width"] !== "0px") ||
        ["::before", "::after"].some((pseudo) => getComputedStyle(top, pseudo).content !== "none")) return null;
    return under;
  }
  const candidates = new Map();
  for (const element of root.matches("img, video") ? [root] : root.querySelectorAll("img, video")) {
    if (!belongs(element)) continue;
    const video = element.tagName === "VIDEO";
    // Instagram keeps a separate photo of the poster in a video cell while
    // the player is buffering or off screen. It isn't another carousel item.
    if (instagram && !video && element.closest("li")?.querySelector("video")) continue;
    const box = element.getBoundingClientRect();
    const width = video ? element.videoWidth : element.naturalWidth;
    const height = video ? element.videoHeight : element.naturalHeight;
    if (!video && (Math.min(width, height) < 140 || (box.width && box.width < 96))) continue;
    const url = element.currentSrc || element.src;
    if (url.length > 8192 || (!video && !url.startsWith("https:"))) continue;
    const kind = video ? "video" : "image";
    let slide = element.closest("[aria-posinset]")?.getAttribute("aria-posinset");
    if (!slide && instagram) {
      const cell = element.closest("li");
      const shift = /^translateX\((\d+(?:\.\d+)?)px\)$/.exec(cell?.style.transform ?? "");
      const width = cell?.getBoundingClientRect().width;
      if (shift && width) slide = String(1 + Math.round(Number(shift[1]) / width));
    }
    const item = { url, kind, width, height,
      slide: /^[1-9]\d?$/.test(slide ?? "") ? slide : null,
      visible: box.width > 0 && box.height > 0 && hitMedia(box.x + box.width / 2, box.y + box.height / 2) === element,
    };
    if (!pickable || pickable.some((choice) => choice.kind === kind && choice.url === url)) candidates.set(element, item);
    if (candidates.size >= 64) break;
  }
  if (!pickable) return [...candidates.values()];
  if (!candidates.size) return [];

  // A single deliberate click, even on a transparent carousel overlay. A
  // different click or Escape cancels. Never leave a content script installed.
  return new Promise((resolve) => {
    const timer = setTimeout(() => finish(), 15000);
    function finish(item) {
      clearTimeout(timer);
      delete globalThis.fetchpathCancelPick;
      window.removeEventListener("click", click, true);
      window.removeEventListener("keydown", key, true);
      window.removeEventListener("pagehide", cancel);
      resolve(item ? [item] : []);
    }
    function cancel() { finish(); }
    function key(event) { if (event.key === "Escape") cancel(); }
    function click(event) {
      if (!event.isTrusted || event.button !== 0 || !event.detail) return;
      if (location.href !== page || event.target.closest("button,input")) return cancel();
      if (event.target !== document.elementFromPoint(event.clientX, event.clientY)) return cancel();
      const hit = hitMedia(event.clientX, event.clientY);
      const item = candidates.get(hit);
      if (!item || !belongs(hit) || (hit.currentSrc || hit.src) !== item.url) return cancel();
      event.preventDefault();
      event.stopImmediatePropagation();
      finish(item);
    }
    globalThis.fetchpathCancelPick = cancel;
    window.addEventListener("click", click, true);
    window.addEventListener("keydown", key, true);
    window.addEventListener("pagehide", cancel);
  });
}

// Runs in the isolated world of a single watch page. Use YouTube's own
// offline action. Never touch sign-in, purchases, confirmations or removal.
async function youtubeDownload(page) {
  const id = new URL(page).searchParams.get("v");
  const visible = (node) => node.getClientRects().length && getComputedStyle(node).visibility === "visible" &&
    !node.closest('[hidden],[disabled],[aria-disabled=true],[aria-hidden=true]');
  const one = (root, selector) => {
    const found = [...root.querySelectorAll(selector)].filter(visible);
    return found.length === 1 ? found[0] : null;
  };
  const watch = one(document, "ytd-watch-flexy[video-id]");
  const current = () => watch?.isConnected && watch.getAttribute("video-id") === id &&
    location.href === page && document.visibilityState === "visible" && visible(watch) &&
    !watch.querySelector("#movie_player.ad-showing") &&
    ![...document.querySelectorAll('[role="dialog"],tp-yt-paper-dialog')].some(visible);
  if (!current()) return "post_changed";
  const actions = one(watch, "ytd-watch-metadata ytd-menu-renderer");
  if (!actions) return "youtube_unavailable";
  const menu = "ytd-menu-popup-renderer";
  if ([...document.querySelectorAll(menu)].some(visible)) return "youtube_unavailable";
  const target = one(actions, "ytd-download-button-renderer button, yt-download-button-view-model button");
  if (!target) {
    const more = one(actions, "#button-shape button");
    if (!more || !/^(More actions|Mais ações|Más acciones)$/i.test(more.ariaLabel ?? "")) return "youtube_unavailable";
    // The shared popup has no reliable association with this watch action.
    // Leave its Download option for the person to select.
    more.click();
    return current() ? "menu" : "post_changed";
  }
  const label = target?.innerText.trim() || target?.ariaLabel;
  if (!target || !/^(Download|Baixar|Fazer download|Descargar)$/i.test(label ?? "")) return "youtube_unavailable";
  if (!current()) return "post_changed";
  target.click();
  return "requested";
}

async function postAction(message) {
  const { page, tabId, type } = message;
  const post = policy.socialPost(page);
  const current = async () => {
    const [tab] = await browserApi.tabs.query({ active: true, lastFocusedWindow: true });
    if (!post || tab?.id !== tabId || tab.url !== page || tab.incognito || anyExcluded([page], await readState())) return null;
    return tab;
  };
  if (!await current()) return { reason: "post_changed" };
  if (type === "youtube_download") {
    const url = new URL(page);
    if (message.useSession !== true || post.site !== "YouTube" || url.origin !== "https://www.youtube.com" ||
        url.pathname !== "/watch" || url.searchParams.getAll("v").length !== 1) return { reason: "youtube_unavailable" };
    const [frame] = await browserApi.scripting.executeScript({
      target: { tabId }, func: youtubeDownload, args: [page],
    });
    return frame?.result === "menu" ? { menu: true }
      : frame?.result === "requested" ? { requested: true }
      : { reason: frame?.result === "post_changed" ? "post_changed" : "youtube_unavailable" };
  }
  const scan = async (choices) => {
    const [frame] = await browserApi.scripting.executeScript({
      target: { tabId }, func: readPostMedia, args: [page, post.link, choices],
    });
    return frame?.result ?? [];
  };
  const state = await readState();
  const items = [];
  const streamSlides = new Set();
  let stream = post.site === "YouTube";
  for (const item of stream ? [] : await scan(null)) {
    if (!policy.postFile(post.site, item.kind, item.url)) {
      if (item.kind === "video") {
        stream = true;
        if (item.slide) streamSlides.add(item.slide);
      }
      continue;
    }
    if (anyExcluded([item.url], state) || items.some((other) => other.url === item.url)) continue;
    items.push(item);
    if (items.length === 20) break;
  }
  if (type === "list_post") return { items, stream, streamSlides: [...streamSlides] };
  const choices = new Map(message.choices?.map(({ url, captureId }) => [url, captureId]));
  // Preserve popup order even if the page rearranged its loaded slides.
  const selected = type === "pick_post" ? await scan(items)
    : [...choices.keys()].map((url) => items.find((item) => item.url === url));
  if (!selected.length || selected.some((item) => !item)) return { reason: "post_changed" };
  const sent = [];
  try {
    for (const item of selected) {
      const tab = await current();
      if (!tab || !items.some((choice) => choice.url === item.url)) return { sent, reason: "post_changed" };
      if (type === "pick_post" && !(await scan(null)).some((entry) => entry.url === item.url)) return { sent, reason: "post_changed" };
      const response = await sendLink(item.url, tab, {
        chosenBy: "embedded", chosenIn: page, captureId: choices.get(item.url),
        useSession: message.useSession === true, stillCurrent: current,
      });
      if (!response?.accepted) return { sent, reason: response?.reason ?? "capture_failed" };
      sent.push(item.url);
    }
  } catch {
    return { sent, reason: "post_unavailable" };
  }
  return { sent };
}

function handleMessage(message, sender) {
  if (["list_post", "send_post", "pick_post", "youtube_download"].includes(message?.type)) {
    if (sender.url !== browserApi.runtime.getURL("popup.html")) return undefined;
    if (message.type === "pick_post") {
      void postAction(message).then((reply) => {
        if (!reply.sent?.length) return setBadge("—", "#6b7280");
      }).catch(() => setBadge("!", "#a33a2b"));
      return Promise.resolve({ picking: true });
    }
    return postAction(message).catch(() => ({ reason: "post_unavailable" }));
  }
  if (message?.type === "get_state") return readState();
  if (message?.type === "probe") return probe();
  if (message?.type === "send_link" && message.url) {
    const pageTitle = typeof message.pageTitle === "string" ? message.pageTitle : undefined;
    const captureId = typeof message.captureId === "string" && message.captureId ? message.captureId : undefined;
    return sendLink(message.url, sender.tab ?? { url: message.url }, { pageTitle, captureId });
  }
  if (message?.type === "set_auto_capture") {
    const clear = message.claimPending ? withPendingLock(() => clearPendingKey("pendingAutoCapture")) : Promise.resolve();
    return clear.then(() => setAutoCapture(Boolean(message.enabled)));
  }
  if (message?.type === "set_excluded" && message.url) return setOriginExcluded(message.url, Boolean(message.excluded));
  return undefined;
}

browserApi.runtime.onMessage.addListener((message, sender, sendResponse) => {
  const result = handleMessage(message, sender);
  if (!result) return undefined;
  // Support both Chromium callback-based sendResponse and Promise-based callers.
  if (typeof sendResponse === "function" && !globalThis.browser) {
    Promise.resolve(result).then(sendResponse, (error) =>
      sendResponse({ accepted: false, reason: error?.message ?? "capture_failed" }),
    );
    return true;
  }
  return result;
});
