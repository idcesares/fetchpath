const api = globalThis.browser ?? globalThis.chrome;

const statusText = document.getElementById("status");
const statusHelp = document.getElementById("status-help");
const versionBadge = document.getElementById("version");
const sendPage = document.getElementById("send-page");
const siteCookiesRow = document.getElementById("site-cookies-row");
const siteCookies = document.getElementById("site-cookies");
const siteCookiesLabel = document.getElementById("site-cookies-label");
const siteCookiesHelp = document.getElementById("site-cookies-help");
const autoCapture = document.getElementById("auto-capture");
const result = document.getElementById("result");
const recentSection = document.getElementById("recent-section");
const recent = document.getElementById("recent");
const postSection = document.getElementById("post");
const postHelp = document.getElementById("post-help");
const postItems = document.getElementById("post-items");
const postActions = document.getElementById("post-actions");
const sendItems = document.getElementById("send-items");
const pickItem = document.getElementById("pick-item");
const copyPost = document.getElementById("copy-post");

const REASONS = {
  post_changed: "The post or its media changed. Reopen Fetchpath on the post.",
  post_unavailable: "Couldn't read this post. Check site access or right-click the image to send it.",
  native_host_unavailable: "Fetchpath isn't installed on this computer, or couldn't be started.",
  native_host_timeout: "Fetchpath took too long to answer. Try again once it is running.",
  capture_failed: "Fetchpath couldn't take this download.",
  site_permission_denied: "Fetchpath needs permission for this site to pass on your sign-in.",
  site_excluded: "Fetchpath is blocked on this website. Turn on 'Allow Fetchpath on this website' below to enable it.",
  unsupported_scheme: "Only http and https pages can be sent.",
  "bridge.invalid_filename": "This page's file name could not be saved safely on Windows.",
  "bridge.invalid_cookie": "One of the site's cookies could not be passed to Fetchpath.",
  "bridge.cookie_scope_mismatch": "One of the site's cookies did not match this address.",
  "bridge.too_many_cookies": "This site sent more cookies than Fetchpath accepts at once.",
  "bridge.unsupported_method": "Only standard GET downloads can be sent to Fetchpath.",
  "bridge.unsupported_scheme": "Only http and https pages can be sent.",
  "bridge.invalid_url": "This link isn't a valid web address.",
  "bridge.url_credentials_rejected": "Links with an embedded username or password can't be sent.",
  "bridge.invalid_referrer": "This page's referrer address wasn't valid.",
  "bridge.explicit_action_required": "Start this send from the Fetchpath menu or button.",
  "contract.idempotency_conflict": "This link collided with an earlier capture. Try sending it again.",
  "contract.unsupported_version": "The Fetchpath extension and desktop app are out of sync. Reinstall Fetchpath.",
};

let currentTab = null;
let currentOriginPattern = null;

function pendingStorage() {
  return api.storage?.session ?? api.storage.local;
}

function show(message, ok) {
  result.textContent = message;
  result.dataset.state = ok ? "ok" : "bad";
  result.hidden = false;
}

async function activeTab() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  return tab;
}

function httpUrl(raw) {
  try {
    const url = new URL(raw);
    return ["http:", "https:"].includes(url.protocol) ? url : null;
  } catch {
    return null;
  }
}

async function renderPost(tab, allowed) {
  const post = allowed && FetchpathPolicy.socialPost(tab.url);
  postSection.hidden = !post;
  document.getElementById("send-help").hidden = Boolean(post);
  if (!post) return;
  const page = tab.url;
  const request = (type, choices) => api.runtime.sendMessage({ type, page, tabId: tab.id, choices });
  document.getElementById("post-title").textContent = post.site + " post";
  copyPost.onclick = async () => {
    try {
      await navigator.clipboard.writeText(post.link);
      show("Post link copied.", true);
    } catch {
      show("Couldn't copy. Copy the post address from your browser instead.", false);
    }
  };
  postItems.replaceChildren();
  postActions.hidden = true;
  postHelp.textContent = "Looking for loaded photos and videos…";
  const response = await request("list_post").catch(() => null);
  if (currentTab !== tab) return;
  if (!response?.items) {
    postHelp.textContent = REASONS[response?.reason] ?? REASONS.post_unavailable;
    return;
  }
  const { items, stream, streamSlides = [] } = response;
  const videoHelp = streamSlides.length
    ? "Streaming video on " + (streamSlides.length === 1 ? "slide " : "slides ") + streamSlides.join(", ") + ". Open the video slide, then choose Review post in Fetchpath. "
    : "Review the post for video and audio options. ";
  if (!items.length) {
    postHelp.textContent = stream ? videoHelp
      : "No direct files found. Open a slide and reopen Fetchpath, or send the post for inspection.";
    return;
  }
  postActions.hidden = false;
  sendPage.classList.add("secondary");
  postHelp.textContent = (items.length > 1 ? items.length + " direct files. " : "") +
    (stream ? videoHelp : "") +
    "For more slides, advance the carousel and reopen Fetchpath. Pick on page gives you 15 seconds to click an item.";
  const choices = new Map();
  function updateSelection() {
    const count = [...choices.values()].filter((box) => box.checked).length;
    sendItems.disabled = count === 0;
    sendItems.textContent = count ? "Send selected (" + count + ")" : "Send selected";
  }
  for (const [index, item] of items.entries()) {
    const label = document.createElement("label");
    label.className = "switch";
    const box = document.createElement("input");
    box.type = "checkbox";
    box.dataset.captureId = crypto.randomUUID();
    box.onchange = updateSelection;
    choices.set(item.url, box);
    const dimensions = document.createElement("small");
    if (item.width && item.height) dimensions.textContent = item.width + " × " + item.height;
    const name = document.createElement("span");
    name.textContent = (item.slide ? "Slide " + item.slide : "Item " + (index + 1)) +
      (item.kind === "image" ? " · Photo" : " · Video") + (item.visible ? " · In view" : "");
    label.append(box, name, dimensions);
    postItems.append(label);
  }
  updateSelection();
  pickItem.onclick = async () => {
    const reply = await request("pick_post").catch(() => null);
    if (reply?.picking) window.close();
    else show(REASONS.post_unavailable, false);
  };
  sendItems.onclick = async () => {
    const selected = [...choices].filter(([, box]) => box.checked).map(([url, box]) => ({ url, captureId: box.dataset.captureId }));
    sendItems.disabled = pickItem.disabled = true;
    for (const box of choices.values()) box.disabled = true;
    show("Sending…", true);
    const reply = await request("send_post", selected).catch(() => null);
    const sent = reply?.sent ?? [];
    for (const [url, box] of choices) {
      if (sent.includes(url)) {
        box.checked = false;
        box.dataset.sent = "true";
      }
      box.disabled = Boolean(box.dataset.sent);
    }
    pickItem.disabled = false;
    updateSelection();
    const ok = sent.length === selected.length;
    show("Sent " + sent.length + " of " + selected.length + ". " + (ok ? "" : REASONS[reply?.reason] ?? REASONS.capture_failed), ok);
  };
}

async function render() {
  const [connection, state, tab] = await Promise.all([
    api.runtime.sendMessage({ type: "probe" }),
    api.runtime.sendMessage({ type: "get_state" }),
    activeTab(),
  ]);
  currentTab = tab ?? null;
  const tabUrl = httpUrl(tab?.url ?? "");
  currentOriginPattern = tabUrl ? `${tabUrl.protocol}//${tabUrl.hostname}/*` : null;
  const excludedOrigins = Array.isArray(state?.excludedOrigins) ? state.excludedOrigins : [];
  const siteAllowed = tabUrl ? !excludedOrigins.includes(tabUrl.origin) : false;
  const manifestVersion = api.runtime.getManifest?.()?.version;
  if (manifestVersion && versionBadge) {
    versionBadge.textContent = `v${manifestVersion}`;
    versionBadge.hidden = false;
  }
  const connected = connection?.connected === true;
  statusText.dataset.state = connected ? "ok" : "bad";
  statusText.textContent = connected ? "Connected to Fetchpath" : "Fetchpath isn't answering";
  statusHelp.hidden = connected;
  sendPage.disabled = !tabUrl || !siteAllowed;
  sendPage.textContent = tabUrl && !siteAllowed ? "Blocked on this website" : "Send this page to Fetchpath";
  sendPage.classList.remove("secondary");
  if (siteAllowed && FetchpathPolicy.socialPost(tab.url)) sendPage.textContent = "Review post in Fetchpath";
  void renderPost(tab, siteAllowed);
  siteCookiesRow.hidden = !tabUrl;
  siteCookiesHelp.hidden = !tabUrl;
  if (tabUrl) {
    siteCookiesLabel.textContent = `Allow Fetchpath on ${tabUrl.hostname}`;
    siteCookies.checked = siteAllowed;
  }
  autoCapture.checked = state?.autoCapture === true;

  const events = (state?.events ?? []).filter((event) => event.redactedUrl).slice(-5).reverse();
  recentSection.hidden = events.length === 0;
  recent.replaceChildren(
    ...events.map((event) => {
      const item = document.createElement("li");
      item.textContent = `${event.accepted ? "✓" : "✕"} ${event.redactedUrl}`;
      item.title = event.redactedUrl;
      return item;
    }),
  );
}

sendPage.addEventListener("click", async () => {
  sendPage.disabled = true;
  show("Sending…", true);
  try {
    const tab = (await activeTab()) ?? currentTab;
    const url = httpUrl(tab?.url ?? "");
    if (!url) {
      show(REASONS.unsupported_scheme, false);
      return;
    }
    const response = await api.runtime.sendMessage({
      type: "send_link",
      url: tab.url,
      pageTitle: tab.title ?? "",
    });
    if (response?.accepted) show("Sent. Fetchpath will open with it.", true);
    else show(REASONS[response?.reason] ?? `Fetchpath couldn't take it (${response?.reason ?? "unknown"}).`, false);
  } catch (error) {
    show(`Fetchpath couldn't send this page (${error?.message ?? "unknown"}).`, false);
  } finally {
    sendPage.disabled = false;
  }
  await render().catch(() => {});
});

siteCookies.addEventListener("change", async () => {
  const tab = (await activeTab()) ?? currentTab;
  const url = httpUrl(tab?.url ?? "");
  if (!url) return;
  const allow = siteCookies.checked;
  await api.runtime.sendMessage({
    type: "set_excluded",
    url: url.href,
    excluded: !allow,
  });
  await render().catch(() => {});
  show(
    allow
      ? `Fetchpath is allowed on ${url.hostname}.`
      : `Fetchpath is blocked on ${url.hostname}.`,
    true,
  );
});

autoCapture.addEventListener("change", async () => {
  if (autoCapture.checked) {
    // Chrome's permission prompt can close the popup before set_auto_capture
    // runs; record pendingAutoCapture synchronously so background.js finishes
    // enabling automatic capture when the user clicks Allow.
    const pendingWrite = pendingStorage().set({ pendingAutoCapture: { at: Date.now() } });
    const granted = await api.permissions
      .request({
        permissions: ["downloads"],
      })
      .catch(() => false);
    await pendingWrite.catch(() => {});
    if (!granted) {
      await pendingStorage().remove("pendingAutoCapture").catch(() => {});
      autoCapture.checked = false;
      show("Automatic sending needs permission to watch downloads in this browser.", false);
      return;
    }
  }
  await api.runtime.sendMessage({
    type: "set_auto_capture",
    enabled: autoCapture.checked,
    claimPending: true,
  });
  const enabled = autoCapture.checked;
  await render().catch(() => {});
  show(enabled ? "Downloads will go to Fetchpath." : "Downloads will stay in the browser.", true);
});

void render();
