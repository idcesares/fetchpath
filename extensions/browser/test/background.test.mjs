import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

function harness(userAgent = "", userAgentData) {
  const state = {};
  const events = {};
  const nativeRequests = [];
  let messageListener;
  const noOpEvent = { addListener() {} };
  const browser = {
    storage: {
      local: {
        async get() { return { ...state }; },
        async set(values) { Object.assign(state, values); },
        async remove(key) { delete state[key]; },
      },
    },
    permissions: {
      async contains() { return true; },
      async request() { return true; },
      onAdded: noOpEvent,
    },
    cookies: {
      async getAll() {
        return [{
          name: "session",
          value: "cookie-secret",
          domain: "files.example.test",
          path: "/",
          secure: true,
          hostOnly: true,
        }];
      },
    },
    runtime: {
      getManifest: () => ({ version_name: "0.5.1 + abcdef1234567890" }),
      onInstalled: { addListener(listener) { events.installed = listener; } },
      onStartup: { addListener(listener) { events.startup = listener; } },
      onMessage: { addListener(listener) { messageListener = listener; } },
      async sendNativeMessage(host, request) {
        nativeRequests.push({ host, request });
        return { accepted: true, deduplicated: false };
      },
    },
    contextMenus: {
      async removeAll() {},
      create() {},
      onClicked: noOpEvent,
    },
    action: {
      async setBadgeBackgroundColor() {},
      async setBadgeText() {},
    },
  };
  const context = vm.createContext({
    URL,
    browser,
    navigator: { userAgent, userAgentData },
    crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000001" },
    setTimeout() {},
    clearTimeout() {},
  });
  vm.runInContext(readFileSync(new URL("../policy.js", import.meta.url), "utf8"), context);
  vm.runInContext(readFileSync(new URL("../background.js", import.meta.url), "utf8"), context);
  return { state, events, nativeRequests, sendMessage: (message, sender) => messageListener(message, sender) };
}

test("install, browser startup and popup report only browser family and loaded revision", async () => {
  for (const browser of ["Chrome", "Edge"]) {
    const app = harness("private-UA Chrome/150.0 " + (browser === "Edge" ? "Edg/150.0" : ""));
    app.events.installed();
    app.events.startup();
    await app.sendMessage({ type: "probe" }, {});
    assert.equal(app.nativeRequests.length, 3);
    for (const { request } of app.nativeRequests) {
      assert.deepEqual({ ...request }, { type: "probe", schema_version: 1, browser, revision: "abcdef1234567890" });
    }
  }
  const app = harness("Chrome/150.0", { brands: [{ brand: "Microsoft Edge" }] });
  app.events.installed();
  assert.equal(app.nativeRequests[0].request.browser, "Edge");
  const other = harness("Chrome/150.0", { brands: [{ brand: "Chromium" }] });
  other.events.installed();
  assert.deepEqual({ ...other.nativeRequests[0].request }, { type: "probe", schema_version: 1 });
});

test("the popup only reloads changed bundled files after an explicit click", async () => {
  for (const installed of ["same", "updated", null]) {
    const nodes = new Map();
    const document = {
      getElementById(id) {
        if (!nodes.has(id)) nodes.set(id, {
          hidden: true, dataset: {}, classList: { remove() {} }, replaceChildren() {},
          addEventListener(event, fn) { this[event] = fn; },
        });
        return nodes.get(id);
      },
    };
    let reloads = 0;
    const runtime = {
      getManifest: () => ({ version_name: "same" }),
      getURL: (file) => "chrome-extension://test/" + file,
      sendMessage: async () => ({ connected: true }),
      reload: () => { reloads++; },
    };
    const context = vm.createContext({
      document, URL, chrome: { runtime, tabs: { query: async () => [] } },
      fetch: async (url) => ({
        ok: url === "chrome-extension://test/manifest.json",
        json: async () => ({ version_name: installed }),
      }),
    });
    vm.runInContext(readFileSync(new URL("../popup.js", import.meta.url), "utf8"), context);
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(reloads, 0);
    assert.equal(document.getElementById("extension-update").hidden, installed !== "updated");
    if (installed === "updated") {
      document.getElementById("reload-extension").click();
      assert.equal(reloads, 1);
    }
  }
});

test("excluded origins never reach native messaging and explicit authenticated sends stay redacted", async () => {
  const app = harness();
  const page = "https://files.example.test/downloads?account=private";
  const link = "https://files.example.test/archive.zip?token=top-secret";
  await app.sendMessage({ type: "set_excluded", url: page, excluded: true }, {});
  const excluded = await app.sendMessage({ type: "send_link", url: link }, { tab: { url: page } });
  assert.equal(excluded.reason, "site_excluded");
  assert.equal(app.nativeRequests.length, 0);

  await app.sendMessage({ type: "set_excluded", url: page, excluded: false }, {});
  const accepted = await app.sendMessage({ type: "send_link", url: link }, { tab: { url: page } });
  assert.equal(accepted.accepted, true);
  assert.equal(app.nativeRequests.length, 1);
  assert.equal(app.nativeRequests[0].request.cookies[0].value, "cookie-secret");
  assert.equal(app.nativeRequests[0].request.user_initiated, true);
  const persistedExtensionState = JSON.stringify(app.state);
  assert.doesNotMatch(persistedExtensionState, /top-secret|cookie-secret|account=private/);
});

test("the popup's send names the page from its title", async () => {
  const app = harness();
  const sent = await app.sendMessage(
    { type: "send_link", url: "https://example.test/", pageTitle: "Example Domain" },
    {},
  );
  assert.equal(sent.accepted, true);
  assert.equal(app.nativeRequests[0].request.suggested_filename, "Example Domain.html");
});

function automaticHarness({ hostAccepts = true, siteAllowed = true, cookies = [], tab, media = [], queryTab = () => tab, fetch } = {}) {
  const state = {};
  const nativeRequests = [];
  const calls = [];
  let downloadListener;
  let menuListener;
  let messageListener;
  const noOpEvent = { addListener() {} };
  const browser = {
    storage: { local: { async get() { return { ...state }; }, async set(values) { Object.assign(state, values); }, async remove(key) { delete state[key]; } } },
    permissions: {
      async contains({ origins }) { return siteAllowed || !origins; },
      async request() { throw new Error("no user gesture on the automatic path"); },
      onAdded: noOpEvent,
    },
    cookies: { async getAll() { return cookies; } },
    tabs: { async query() { return [queryTab()]; } },
    scripting: { async executeScript({ target }) {
      assert.equal(target.tabId, tab.id);
      calls.push(["scan"]);
      return [{ result: media }];
    } },
    runtime: {
      getURL: (path) => "chrome-extension://test/" + path,
      onInstalled: noOpEvent,
      onStartup: noOpEvent,
      onMessage: { addListener(listener) { messageListener = listener; } },
      async sendNativeMessage(host, request) {
        nativeRequests.push(request);
        if (!hostAccepts) throw new Error("host missing");
        return { accepted: true };
      },
    },
    contextMenus: { async removeAll() {}, create() {}, onClicked: { addListener(listener) { menuListener = listener; } } },
    action: { async setBadgeBackgroundColor() {}, async setBadgeText() {} },
    downloads: {
      onCreated: { addListener(listener) { downloadListener = listener; } },
      async cancel(id) { calls.push(["cancel", id]); },
      async erase(query) { calls.push(["erase", query.id]); },
      async download(options) { calls.push(["download", options.url]); },
    },
  };
  const context = vm.createContext({
    URL,
    browser,
    fetch,
    AbortSignal,
    crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000002" },
    setTimeout() {},
    clearTimeout() {},
  });
  vm.runInContext(readFileSync(new URL("../policy.js", import.meta.url), "utf8"), context);
  vm.runInContext(readFileSync(new URL("../background.js", import.meta.url), "utf8"), context);
  const settle = () => new Promise((resolve) => setImmediate(resolve));
  return {
    nativeRequests,
    calls,
    send: (message) => messageListener(message, {}),
    popup: (message) => messageListener(message, { url: browser.runtime.getURL("popup.html") }),
    enable: () => messageListener({ type: "set_auto_capture", enabled: true }, {}),
    download: async (item) => { downloadListener(item); for (let i = 0; i < 20; i++) await settle(); },
    menu: async (info, tab) => { menuListener(info, tab); for (let i = 0; i < 20; i++) await settle(); },
  };
}

const started = { id: 7, url: "https://files.example.test/big.iso", state: "in_progress", referrer: "https://files.example.test/" };

test("post selections recheck the tab and loaded items, scope cookies and keep signatures out of storage", async () => {
  const page = "https://www.instagram.com/p/ABC/?img_index=2";
  const tab = { url: page, id: 1 };
  const image = "https://media.cdninstagram.com/a.jpg?sig=sensitive";
  const video = "https://media.cdninstagram.com/b.mp4";
  const media = [{ kind: "image", url: image }, { kind: "image", url: image },
    { kind: "video", url: video }, { kind: "video", slide: "3", url: "blob:https://www.instagram.com/stream" }];
  const cookies = ["strict", "lax", "no_restriction"].map((sameSite) => ({
    name: sameSite, sameSite, value: "private", domain: "media.cdninstagram.com", path: "/", secure: true, hostOnly: true,
  }));
  const app = automaticHarness({ cookies, tab, media });
  const list = { type: "list_post", tabId: 1, page };
  assert.equal(await app.send(list), undefined);
  const found = await app.popup(list);
  assert.deepEqual(Array.from(found.items, (item) => item.url), [image, video]);
  assert.equal(found.stream, true);
  assert.deepEqual(Array.from(found.streamSlides), ["3"]);
  assert.equal(app.nativeRequests.length, 0);
  const send = { ...list, type: "send_post", useSession: true, choices: [image, video].map((url, i) => ({ url, captureId: "id-" + i })) };
  assert.equal((await app.popup(send)).sent.length, 2);
  assert.deepEqual(app.nativeRequests.map((capture) => capture.url), [image, video]);
  assert.deepEqual(app.nativeRequests.map((capture) => capture.capture_id), ["id-0", "id-1"]);
  assert.equal(app.nativeRequests[0].referrer, null);
  assert.deepEqual(Array.from(app.nativeRequests[0].cookies, (cookie) => cookie.name), ["no_restriction"]);
  assert.doesNotMatch(JSON.stringify(await app.send({ type: "get_state" })), /sensitive|private/);
  media.pop();
  media.pop();
  assert.equal((await app.popup(send)).reason, "post_changed");
  await app.send({ type: "set_excluded", url: image, excluded: true });
  assert.equal((await app.popup(list)).items.length, 0);
  const scans = app.calls.length;
  tab.url = "https://www.instagram.com/p/DIFFERENT/";
  assert.equal((await app.popup(send)).reason, "post_changed");
  tab.url = page;
  await app.send({ type: "set_excluded", url: page, excluded: true });
  assert.equal((await app.popup(list)).reason, "post_changed");
  assert.equal(app.calls.length, scans);
  assert.equal(app.nativeRequests.length, 2);
});

test("Instagram sends check image bytes without sharing credentials and default to a public file request", async () => {
  const page = "https://www.instagram.com/p/ABC/";
  const tab = { url: page, id: 8 };
  const url = "https://s.cdninstagram.com/photo.png?sig=secret";
  const probes = [];
  const app = automaticHarness({ tab, media: [{ kind: "image", url }],
    cookies: [{ name: "a", value: "private", domain: "s.cdninstagram.com", sameSite: "no_restriction", path: "/", secure: true }],
    async fetch(raw, options) {
      probes.push({ raw, options });
      const range = probes.length > 2 ? "bytes 4-7/80" : "bytes 0-3/80";
      return new Response(Uint8Array.of(255, 216, 255, 224), { status: 206, headers: { "Content-Range": range } });
    },
  });
  const request = { tabId: tab.id, page, choices: [{ url, captureId: "one" }] };
  await app.popup({ ...request, type: "list_post" });
  assert.equal(probes.length, 0);
  await app.popup({ ...request, type: "send_post" });
  assert.equal(probes[0].raw, url);
  assert.equal(probes[0].options.credentials, "omit");
  assert.equal(probes[0].options.redirect, "error");
  assert.equal(probes[0].options.headers.Range, "bytes=0-15");
  assert.equal(app.nativeRequests[0].suggested_filename, "photo.jpg");
  assert.equal(app.nativeRequests[0].cookies.length, 0);
  await app.menu({ menuItemId: "fetchpath-send-image", srcUrl: url }, tab);
  assert.equal(app.nativeRequests[1].suggested_filename, "photo.jpg");
  await app.menu({ menuItemId: "fetchpath-send-image", srcUrl: url }, tab);
  assert.equal(app.nativeRequests[2].suggested_filename, "photo.png");
});

test("YouTube session requests require the popup and the current, allowed watch page and never forward credentials", async () => {
  const page = "https://www.youtube.com/watch?v=example";
  const tab = { url: page, id: 5 };
  const request = { type: "youtube_download", page, tabId: tab.id, useSession: true };
  const app = automaticHarness({ tab, media: "requested",
    cookies: [{ name: "a", value: "private", domain: "www.youtube.com", path: "/", secure: true }] });
  assert.equal(await app.send(request), undefined);
  assert.equal((await app.popup({ ...request, useSession: false })).reason, "youtube_unavailable");
  assert.equal((await app.popup({ ...request, tabId: 11 })).reason, "post_changed");
  assert.equal(app.calls.length, 0);
  assert.equal((await app.popup(request)).requested, true);
  assert.equal(app.nativeRequests.length, 0);
  await app.send({ type: "send_link", url: page });
  assert.equal(app.nativeRequests[0].cookies.length, 0);
  await app.send({ type: "set_excluded", url: page, excluded: true });
  assert.equal((await app.popup(request)).reason, "post_changed");
  assert.equal(app.calls.length, 1);
});

test("a later tab failure preserves acknowledged post items and retry identity", async () => {
  const page = "https://www.instagram.com/p/ABC/";
  const tab = { url: page, id: 2 };
  const media = ["one", "two"].map((name) => ({ kind: "image", url: "https://s.cdninstagram.com/" + name + ".jpg" }));
  let queries = 0;
  const app = automaticHarness({ tab, media: [...media].reverse(), queryTab() {
    if (++queries === 4) throw new Error("tab unavailable");
    return tab;
  } });
  const choices = media.map(({ url }, i) => ({ url, captureId: "selected-" + i }));
  const request = { type: "send_post", tabId: 2, page, choices };
  const result = await app.popup(request);
  assert.deepEqual(Array.from(result.sent), [media[0].url]);
  assert.equal(result.reason, "post_unavailable");
  await app.popup({ ...request, choices: choices.slice(1) });
  assert.deepEqual(app.nativeRequests.map((capture) => capture.capture_id), ["selected-0", "selected-1"]);
});

test("a partial social video and a YouTube player send the post for quality inspection", async () => {
  const app = automaticHarness();
  const ig = "https://www.instagram.com/reel/ABC/";
  const yt = "https://www.youtube.com/watch?v=ABC";
  await app.menu({ menuItemId: "fetchpath-send-media", srcUrl: "https://v.cdninstagram.com/a.mp4?bytestart=100" }, { url: ig });
  await app.menu({ menuItemId: "fetchpath-send-media", srcUrl: "https://v.example.test/playback" }, { url: yt });
  assert.deepEqual(app.nativeRequests.map((capture) => capture.url), [ig, yt]);
});

test("automatic capture does nothing until the person turns it on", async () => {
  const app = automaticHarness();
  await app.download(started);
  assert.equal(app.nativeRequests.length, 0);
  assert.deepEqual(app.calls, []);
});

test("an automatic capture moves the download from the browser to Fetchpath", async () => {
  const app = automaticHarness();
  await app.enable();
  await app.download(started);
  assert.equal(app.nativeRequests.length, 1);
  assert.equal(app.nativeRequests[0].url, started.url);
  assert.deepEqual(app.calls, [["cancel", 7], ["erase", 7]]);
});

test("if Fetchpath cannot take a download the browser gets it back", async () => {
  const app = automaticHarness({ hostAccepts: false });
  await app.enable();
  await app.download(started);
  assert.deepEqual(app.calls, [["cancel", 7], ["erase", 7], ["download", started.url]]);
  // One idempotent retry on MV3 wake hiccup reuses the same capture_id.
  assert.equal(app.nativeRequests.length, 2);
  assert.equal(app.nativeRequests[0].capture_id, app.nativeRequests[1].capture_id);
  // The handed-back download is not captured again.
  await app.download({ ...started, id: 8 });
  assert.equal(app.nativeRequests.length, 2);
});

test("a site without permission is left to the browser, with no prompt", async () => {
  const app = automaticHarness({ siteAllowed: false });
  await app.enable();
  await app.download(started);
  assert.equal(app.nativeRequests.length, 0);
  assert.deepEqual(app.calls, []);
});

test("sending a video element falls back to its page when the source is a stream", async () => {
  const app = automaticHarness();
  const page = { url: "https://video.example.test/watch?v=abc" };
  await app.menu({ menuItemId: "fetchpath-send-media", srcUrl: "blob:https://video.example.test/1" }, page);
  assert.equal(app.nativeRequests[0].url, page.url);
});

test("sending an image element sends its image URL and falls back to the page for non-HTTP sources", async () => {
  const app = automaticHarness();
  const page = { url: "https://images.example.test/gallery" };
  await app.menu(
    { menuItemId: "fetchpath-send-image", srcUrl: "https://cdn.example.test/media/doodle?format=webp" },
    page,
  );
  assert.equal(app.nativeRequests.at(-1).url, "https://cdn.example.test/media/doodle?format=webp");
  assert.equal(app.nativeRequests.at(-1).suggested_filename, "doodle.webp");

  await app.menu(
    { menuItemId: "fetchpath-send-image", srcUrl: "data:image/png;base64,AAAA" },
    page,
  );
  assert.equal(app.nativeRequests.at(-1).url, page.url);
});

test("sending a raw code page preserves its source filename", async () => {
  const app = automaticHarness();
  const tab = { url: "https://raw.githubusercontent.com/org/repo/main/src/main.rs", title: "" };
  await app.menu({ menuItemId: "fetchpath-send-page" }, tab);
  assert.equal(app.nativeRequests.at(-1).url, tab.url);
  assert.equal(app.nativeRequests.at(-1).suggested_filename, "main.rs");
});

test("the page menu names an extensionless page from its title; link and media sends keep the URL's name", async () => {
  const app = automaticHarness();
  const tab = { url: "https://www.linkedin.com/in/alcinei-oliveira-42781750/", title: "Alcinei Oliveira" };
  await app.menu({ menuItemId: "fetchpath-send-page" }, tab);
  assert.equal(app.nativeRequests.at(-1).suggested_filename, "Alcinei Oliveira.html");
  await app.menu({ menuItemId: "fetchpath-send-link", linkUrl: "https://www.linkedin.com/in/someone-else" }, tab);
  assert.equal(app.nativeRequests.at(-1).suggested_filename, "someone-else");
  await app.menu({ menuItemId: "fetchpath-send-media" }, tab);
  assert.equal(app.nativeRequests.at(-1).suggested_filename, "alcinei-oliveira-42781750");
});

test("automatic capture leaves POST downloads on the browser path", async () => {
  const app = automaticHarness();
  await app.enable();
  await app.download({ ...started, id: 12, method: "POST" });
  assert.equal(app.nativeRequests.length, 0);
  assert.deepEqual(app.calls, []);
});

test("automatic capture preserves a safe browser-supplied filename", async () => {
  const app = automaticHarness();
  await app.enable();
  await app.download({
    ...started,
    id: 14,
    url: "https://files.example.test/download?id=99",
    filename: "C:\\Users\\alice\\Downloads\\installer-v2.exe",
  });
  assert.equal(app.nativeRequests.length, 1);
  assert.equal(app.nativeRequests[0].suggested_filename, "installer-v2.exe");
});

test("context menu sends immediately without prompting for site permission and retries one wake hiccup", async () => {
  const state = {};
  const nativeRequests = [];
  let permissionRequestCalls = 0;
  let cookiesReadCalls = 0;
  let menuListener;
  let onInstalledListener;
  let onAddedListener;
  let removeAllCalls = 0;
  const createdMenus = [];
  let failOnce = true;
  const chrome = {
    storage: {
      local: {
        async get(keys) {
          if (typeof keys === "string") return { [keys]: state[keys] };
          return { ...state };
        },
        async set(values) {
          Object.assign(state, values);
        },
        async remove(key) {
          delete state[key];
        },
      },
    },
    permissions: {
      async contains({ permissions }) {
        // Automatic capture permission check returns true; per-site origin permission is NOT granted.
        return Array.isArray(permissions) && permissions.includes("downloads");
      },
      request() {
        permissionRequestCalls += 1;
        throw new Error("manual sends must not prompt for site permission");
      },
      onAdded: { addListener(fn) { onAddedListener = fn; } },
    },
    cookies: {
      async getAll() {
        cookiesReadCalls += 1;
        return [{ name: "secret", value: "s", domain: "cdn.example.test", path: "/", secure: true, hostOnly: true }];
      },
    },
    runtime: {
      onInstalled: { addListener(fn) { onInstalledListener = fn; } },
      onStartup: { addListener() {} },
      onMessage: { addListener() {} },
      async sendNativeMessage(host, request) {
        nativeRequests.push(request);
        if (failOnce) {
          failOnce = false;
          throw new Error("Native host has exited.");
        }
        return { accepted: true, deduplicated: false };
      },
    },
    contextMenus: {
      async removeAll() { removeAllCalls += 1; createdMenus.length = 0; },
      create(item) { createdMenus.push(item); },
      onClicked: { addListener(fn) { menuListener = fn; } },
    },
    action: {
      async setBadgeBackgroundColor() {},
      async setBadgeText() {},
    },
  };
  const context = vm.createContext({
    URL,
    chrome,
    crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000003" },
    setTimeout(fn, ms) {
      if (ms < 1000) fn();
    },
    clearTimeout() {},
  });
  vm.runInContext(readFileSync(new URL("../policy.js", import.meta.url), "utf8"), context);
  vm.runInContext(readFileSync(new URL("../background.js", import.meta.url), "utf8"), context);
  const settle = () => new Promise((resolve) => setImmediate(resolve));
  for (let i = 0; i < 10; i++) await settle();

  // Waking the service worker must not wipe existing context menus until onInstalled/onStartup.
  assert.equal(removeAllCalls, 0);
  onInstalledListener();
  for (let i = 0; i < 10; i++) await settle();
  assert.equal(removeAllCalls, 1);
  assert.deepEqual(
    createdMenus.map((item) => item.id),
    ["fetchpath-send-link", "fetchpath-send-image", "fetchpath-send-media", "fetchpath-send-page"],
  );

  menuListener({ menuItemId: "fetchpath-send-link", linkUrl: "https://cdn.example.test/release.zip" }, { url: "https://example.test/" });
  for (let i = 0; i < 20; i++) await settle();

  assert.equal(permissionRequestCalls, 0, "manual sends never prompt for per-site permission");
  assert.equal(cookiesReadCalls, 0, "cookies are never read when the site is not granted");
  assert.equal(nativeRequests.length, 2, "one idempotent retry recovers from a cold-wake native host error");
  assert.equal(nativeRequests[0].capture_id, nativeRequests[1].capture_id);
  assert.deepEqual(Array.from(nativeRequests[0].cookies), []);
  assert.equal(state.events.at(-1)?.accepted, true);

  // Pending auto-capture completes when the permission grant arrives after popup dismissal,
  // while non-finite timestamps fail closed.
  state.pendingAutoCapture = { at: NaN };
  await onAddedListener({ permissions: ["downloads"], origins: ["http://*/*", "https://*/*"] });
  assert.equal(state.autoCapture, undefined);
  assert.equal(state.pendingAutoCapture, undefined);

  state.pendingAutoCapture = { at: Date.now() };
  await onAddedListener({ permissions: ["downloads"], origins: ["http://*/*", "https://*/*"] });
  assert.equal(state.autoCapture, true);
  assert.equal(state.pendingAutoCapture, undefined);
});

test("popup send_link works without site permission, startup sweeps legacy pendingSend, and disabling auto-capture revokes broad permissions", async () => {
  const localState = {
    pendingSend: { url: "https://private.example.test/file?token=secret", pageTitle: "Secret", at: Date.now() },
  };
  const sessionState = {
    pendingSend: { url: "https://private.example.test/file?token=secret2", pageTitle: "Secret2", at: Date.now() },
  };
  const nativeRequests = [];
  const removedPermissions = [];
  let cookiesReadCalls = 0;
  let messageListener;
  const chrome = {
    storage: {
      local: {
        async get(keys) {
          if (typeof keys === "string") return { [keys]: localState[keys] };
          return { ...localState };
        },
        async set(values) { Object.assign(localState, values); },
        async remove(key) { delete localState[key]; },
      },
      session: {
        async get(keys) {
          if (typeof keys === "string") return { [keys]: sessionState[keys] };
          return { ...sessionState };
        },
        async set(values) { Object.assign(sessionState, values); },
        async remove(key) { delete sessionState[key]; },
      },
    },
    permissions: {
      async contains() { return false; },
      request() { throw new Error("popup send_link must not prompt"); },
      async remove(perms) { removedPermissions.push(perms); return true; },
      onAdded: { addListener() {} },
    },
    cookies: {
      async getAll() {
        cookiesReadCalls += 1;
        return [];
      },
    },
    runtime: {
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      onMessage: { addListener(fn) { messageListener = fn; } },
      async sendNativeMessage(_host, request) {
        nativeRequests.push(request);
        return { accepted: true, deduplicated: false };
      },
    },
    contextMenus: { async removeAll() {}, create() {}, onClicked: { addListener() {} } },
    action: { async setBadgeBackgroundColor() {}, async setBadgeText() {} },
  };
  const context = vm.createContext({
    URL,
    chrome,
    crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000005" },
    setTimeout(fn, ms) { if (ms < 1000) fn(); },
    clearTimeout() {},
  });
  vm.runInContext(readFileSync(new URL("../policy.js", import.meta.url), "utf8"), context);
  vm.runInContext(readFileSync(new URL("../background.js", import.meta.url), "utf8"), context);
  const settle = () => new Promise((resolve) => setImmediate(resolve));
  for (let i = 0; i < 10; i++) await settle();

  // Startup sweeps any legacy unredacted pendingSend from both session and local storage.
  assert.equal(localState.pendingSend, undefined);
  assert.equal(sessionState.pendingSend, undefined);

  const sendMessage = (msg) => new Promise((resolve) => messageListener(msg, {}, resolve));
  const sent = await sendMessage({
    type: "send_link",
    url: "https://public.example.test/video",
    pageTitle: "Public Video",
  });
  assert.equal(sent.accepted, true);
  assert.equal(cookiesReadCalls, 0);
  assert.equal(nativeRequests.length, 1);
  assert.deepEqual(Array.from(nativeRequests[0].cookies), []);

  // Turning off automatic capture revokes the optional downloads permission.
  await sendMessage({ type: "set_auto_capture", enabled: false, claimPending: true });
  assert.equal(localState.autoCapture, false);
  assert.equal(removedPermissions.length, 1);
  assert.deepEqual(Array.from(removedPermissions[0].permissions), ["downloads"]);
  assert.equal(removedPermissions[0].origins, undefined);
});

test("blocking a website stops what its pages send to other addresses", async () => {
  const app = automaticHarness();
  const page = { url: "https://example.test/gallery" };
  const image = { menuItemId: "fetchpath-send-image", srcUrl: "https://cdn.example.test/a.png" };
  await app.send({ type: "set_excluded", url: page.url, excluded: true });
  await app.menu(image, page);
  await app.enable();
  for (const from of [
    { url: "https://example.test/dl", finalUrl: "https://cdn.example.test/a.zip" },
    { url: "https://cdn.example.test/a.zip", referrer: page.url },
  ]) await app.download({ id: 9, state: "in_progress", ...from });
  assert.equal(app.nativeRequests.length, 0);
  assert.deepEqual(app.calls, []);

  await app.send({ type: "set_excluded", url: page.url, excluded: false });
  await app.menu(image, page);
  assert.equal(app.nativeRequests.length, 1);
});

test("a page on another site cannot add cookies the browser would withhold", async () => {
  const cookie = (name, sameSite) => ({
    name, sameSite, value: "v", domain: "files.example.test", path: "/", secure: true, hostOnly: true,
  });
  const app = automaticHarness({
    cookies: [cookie("strict", "strict"), cookie("lax", "lax"), cookie("unset", "unspecified"), cookie("none", "no_restriction")],
  });
  const url = "https://files.example.test/a.png";
  const names = async (info, page) => {
    await app.menu(info, { url: page });
    return Array.from(app.nativeRequests.at(-1).cookies, (entry) => entry.name);
  };
  const image = { menuItemId: "fetchpath-send-image", srcUrl: url };
  const video = { menuItemId: "fetchpath-send-media", srcUrl: url };
  const link = { menuItemId: "fetchpath-send-link", linkUrl: url };
  const all = ["strict", "lax", "unset", "none"];
  assert.deepEqual(await names(image, "https://other.test/"), ["none"]);
  assert.deepEqual(await names(video, "https://other.test/"), ["none"]);
  assert.deepEqual(await names(image, "https://notfiles.example.test/"), ["none"]);
  assert.deepEqual(await names(link, "https://other.test/"), ["lax", "unset", "none"]);
  assert.deepEqual(await names(image, "https://files.example.test/page"), all);
  assert.deepEqual(await names(image, "https://example.test/page"), all);
  assert.deepEqual(await names(image, "http://files.example.test/page"), ["none"]);
  assert.deepEqual(await names(link, "https://files.example.test/page"), all);
  const ad = { frameUrl: "https://other.test/ad" };
  assert.deepEqual(await names({ ...image, ...ad }, "https://files.example.test/page"), ["none"]);
  assert.deepEqual(await names({ ...link, ...ad }, "https://files.example.test/page"), ["lax", "unset", "none"]);
});

test("sending the page from inside a frame sends the page, and private windows are off limits", async () => {
  const app = automaticHarness();
  const page = { url: "https://example.test/article", title: "Article" };
  await app.menu({ menuItemId: "fetchpath-send-page", frameUrl: "https://ads.test/frame" }, page);
  assert.equal(app.nativeRequests[0].url, page.url);
  for (const name of ["chromium", "firefox"]) {
    const manifest = JSON.parse(readFileSync(new URL(`../manifest.${name}.json`, import.meta.url), "utf8"));
    assert.equal(manifest.incognito, "not_allowed");
  }
});
