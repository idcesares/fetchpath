# Production browser capture evidence

Verified 21 September 2026 for FP-013 and acceptance criteria A07/A08.

## Guided installation and updates (FP-172)

The Windows installer offers the desktop guide on its finish page. A custom
installation without Desktop retains the folder instructions. Settings selects
the installed folder in Explorer. Chrome can ignore an external request for
`chrome://extensions`, so the guide also gives the Manage extensions route,
the address and the Load unpacked fallback. Chrome controls installation.

The Browser integration component replaces the unpacked files in place.
`apps/desktop/src-tauri/build.rs` labels the bundled manifest with a revision
of the extension resources, including changes within one release version.
This label compares builds and provides no proof of publisher identity.
The popup compares the loaded manifest with the local file and offers an
explicit reload. Chrome's own Reload action remains available for old popups.

The bundled worker probes at install, reload, startup and popup open. For a
supported Chromium caller, the host saves only a 16-character revision in
`chrome.probe` or `edge.probe` in app data. Settings reads the timestamp and
revision while Integrations is open. This is advisory, shared across profiles
of a browser, and cannot prove that a previously seen extension remains
enabled. An older, untagged probe still receives an acknowledgement.

On 22 December 2026 two local Full 0.5.1 updates replaced all nine extension
resources without changing the key or permissions. The guide selected the
folder in Explorer. Chrome ignored the external navigation request, so the
Extensions page was opened manually. Reloading the existing card checked in.
After the second update, Settings showed **Reload Fetchpath in Chrome**.
The popup's **Reload extension** loaded the new revision and Settings showed
**Chrome connected**. Reopening the popup confirmed the prompt had cleared.
A fresh isolated Chromium run acknowledged the automatic probe without
claiming to be Google Chrome. First-time drag and drop in the personal profile
and Edge runtime behavior were not tested.

## Social publications (FP-169 and FP-170, 21 December 2026)

The toolbar recognizes individual Instagram, Facebook, X, TikTok and YouTube
links. It matches a permalink on the article timestamp or media. On standalone
Instagram posts it checks the media column next to the matching timestamp and
excludes linked recommendations and video posters. It reads
the browser's [selected source](https://developer.mozilla.org/en-US/docs/Web/API/HTMLImageElement/currentSrc)
using [on-demand scripting](https://developer.chrome.com/docs/extensions/reference/api/scripting)
and offers up to 20 distinct files on known media hosts. Selection uses the
existing embedded capture policy, with a stable ID per item for retries in
the same popup. The click picker lasts 15 seconds. Streams and YouTube go to
desktop inspection without exporting cookies to a helper.

Instagram can serve a mixed post as a playlist even in single-video mode.
`adapters/media/src/lib.rs` selects one entry during inspection and download.
An explicit `img_index` must be a single number from 1 through 20 and match
the helper's playlist index. A bare post checks the first item. The extension
labels loaded streaming slides separately from direct files.

[Instagram carousel children](https://developers.facebook.com/docs/instagram-platform/instagram-graph-api/reference/ig-media/children/),
[Facebook attachments](https://developers.facebook.com/docs/graph-api/reference/page-post/attachments/)
and [X media expansions](https://docs.x.com/x-api/users/get-posts) are platform
API features with their own access requirements. The extension uses no API
tokens or private endpoints. [Photo-only Instagram posts can fail video inspection](https://github.com/yt-dlp/yt-dlp/issues/17077).
The desktop therefore offers public preview images separately. Card metadata
does not prove carousel order or availability. Missing indexed images do not
fall back to the first card. An explicit X photo link still checks its image first.

Verified with extension policy, background and Windows native-host tests,
four Rust page-image tests and a production desktop frontend build. Isolated
Chromium fixtures exercised the popup, injected script, mixed selections,
transparent and opaque overlays (including inset shadows), moved elements,
synthetic clicks, unrelated articles, caption backlinks and Facebook IDs
with a simulated native reply. A separate composer
fixture simulated Tauri replies, including a late image result after a mode change.
In signed-in Chrome, two NASA carousels exposed a standalone layout without
an article. A GoPro carousel had video on slides 1 and 3, with a photo between
them. The original engine failed on that post. The locally installed build
downloaded slides 1 and 3 from public links in isolated queues. Both MP4s
had audio and 1080 × 1440 video, lasting 3.946 and 3.087 seconds respectively.
Slide 3 matched the browser player. Video inspection found no media on
slide 2, as expected for a photo. The public image
resolver found no matching metadata for slide 2 and returned no substitute.
On a separate GoPro photo carousel it retrieved a 640 × 640 JPEG preview
through Fetchpath HTTP. An isolated Chromium fixture also checked the
standalone layout and poster exclusion.

In signed-in Chrome the unpacked extension initially failed to read the post.
Reloading the extension cleared the error. With temporary error labels in
place, **Send selected** on slide 2 and **Pick on page** on slide 4 each
produced a different 1080 × 1440 JPEG. Both URLs ended in `.png`, which
the saved names retained. **Review post in Fetchpath** preserved slide 3.
The 1440p download matched the independently downloaded MP4 byte for byte.
All three files decoded. The restored build listed two loaded photos on a
second carousel. Firefox remains unverified.

Separate public link tests produced decodable MP4s with audio on X, Facebook
and TikTok. YouTube played in signed-in Chrome but asked the standalone
helper for bot verification with both yt-dlp 2026.08.19 and 2026.12.12.
`crates/fetchpath-session/src/reconcile.rs` sends the URL to media review
without passing browser credentials to the helper. A browser-wide cookie
export would include [unrelated sites](https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp).
No such export was attempted.

FP-170 makes cookies opt-in for popup selections and picks. A retry in the
same popup keeps the capture ID and requires the same mode, with a fresh
check for a signed-in retry. The existing encrypted native retry policy for
direct files is unchanged. The extension skips cookies for social page review.
On a YouTube watch page it can instead open the selected video's own offline
action. The shared overflow menu has no reliable owner, so the user chooses
Download there. The [offline copy](https://support.google.com/youtube/answer/11977233?hl=en)
stays in YouTube. Signed-in Chrome showed Downloaded and Remove from downloads
after using the site's menu. This does not authenticate the media helper.

Before an explicit Instagram image capture, the extension requests bytes
0–15 without cookies, redirects or referrer and checks the signature. It
accepts a full response or a partial response starting at zero and stops
reading after the header. This is a best-effort filename suggestion. Failed
probes keep the original name, and the native request can receive a different
representation. This check does not validate a completed download.

All 29 extension tests passed, covering opt-in, origin and tab checks,
nonzero ranges, recognized signatures and unknown data. Isolated Chromium
exercised a lost acknowledgement, concurrent popup refresh and fresh consent,
the direct YouTube button, changed video, dialog and shared menu cases, plus
mixed photo and video sends. Replaying the two previously downloaded GoPro
images at PNG addresses through the extension produced two JPG suggestions
at a simulated native host. The range requests carried no cookies or referrer.
After reloading the unpacked build in signed-in Chrome, **Send selected**
on slide 2 (session off) and **Pick on page** on slide 4 (session on) both
saved new `.jpg` files. Each decoded as a 1080 × 1440 JPEG and matched the
prior photo byte for byte. Slide 3 reached desktop review with its index
intact. The default 960p MP4 decoded with VP9 video and AAC audio. Its
3.087 seconds matched the player, and the 92 frames matched the earlier
1440p selection closely (SSIM 0.991 after scaling the reference to 720 × 960).

On the same YouTube video, **Use browser session** opened the menu showing
Remove from downloads and left the offline copy in place. Reopening the
popup reset the choice. **Review post in Fetchpath** reached the desktop
and returned a sign-in error. An isolated check with the installed helper
confirmed a bot verification prompt. Both `inspect_args` and `download_to_work`
in `adapters/media/src/lib.rs` ignore external configuration and have no
browser session input. [yt-dlp documents account risks and unavailable
YouTube OAuth login](https://github.com/yt-dlp/yt-dlp/wiki/Extractors#exporting-youtube-cookies).

For an authenticated file handoff, test a user-selected
[Studio export of an owned upload](https://support.google.com/youtube/answer/56100?hl=en)
before adding a one-shot capture. Confirm that Chrome offers a complete
HTTP GET and that the engine can finish it before the export link expires.
For supported regions, Google's [Data Portability API](https://developers.google.com/data-portability/user-guide/overview)
also covers [uploaded media](https://developers.google.com/data-portability/schema-reference/youtube)
via [signed archive URLs](https://developers.google.com/data-portability/reference/rest/v1/archiveJobs/getPortabilityArchiveState).
Neither route was tested here or provides a general Premium-to-MP4 export.

Unmatched markup, unloaded slides, expiring addresses and sign-in-only streams
remain limitations. [Extractor coverage varies](https://github.com/yt-dlp/yt-dlp/blob/master/supportedsites.md).

## Delivered boundary

Fetchpath exposes an explicit **Send link to Fetchpath** browser context-menu action. Automatic capture is separate and off by default; when enabled it observes browser downloads, hands supported ones to Fetchpath and tries to restart a browser download if the host refuses it. An unsupported URL, denied site permission, excluded origin, POST, or `blob:` workflow remains on the browser path.

Manual sends (**Send link**, **Send page**, **Send video**, and the popup button) send immediately. Since 0.5.1 site access is a required permission and cookies are included by default (owner decision, 13 December 2026; this replaces the FP-143 opt-in): the extension reads only cookies applicable to the selected URL (filtered to RFC 6265 scope and capped at 256) and sends a versioned GET capture over native messaging. For an address a page chose, `SameSite` is honoured (`filterCookiesForPage`), because the page picks its links, images and videos. The extension is `incognito: not_allowed`: the worker would otherwise read the normal profile's cookies. The popup toggle blocks or allows an exact origin, both as the sending page and as the destination; if the browser withholds site access, the send goes out with `cookies: []`. It stores only bounded redacted events: capture ID, query-free/credential-free URL, result, and cookie count. Site exclusions are exact-origin entries in extension-local storage and are checked before cookie or native-host work.

The Windows native host independently enforces its fixed Chrome/Edge extension origin or Firefox add-on ID, a 1 MiB frame limit, schema version, UUID capture identity, explicit-action flag, HTTP(S) GET, no URL-embedded credentials, a safe leaf filename, same-origin redacted referrer, and cookie domain/path/secure scope. Cookie values become libcurl cookie-engine records, so they follow cookie scope rather than a redirect-forwarded raw `Cookie` header.

Signed query values, the origin-only referrer, and cookies are serialized into a current-user DPAPI envelope with application entropy. The public durable inbox contains only an opaque `credential_ref`, request fingerprint, safe filename, and query-free URL. Acknowledgement occurs only after the protected envelope and create-only inbox command have been flushed and synced. Reusing the same capture ID and fingerprint returns the existing result; a different fingerprint is an idempotency conflict.

The native host nudges the engine (`TakeBrowserCaptures`, FP-056), which ingests the inbox directly (starting `fetchpath.exe` if needed) and commits each queue record before marking the inbox processed, detecting an already-ingested credential reference after a crash between those steps. Browser jobs choose a non-conflicting filename in the user's Downloads directory. A context-menu page send whose URL has no file extension suggests `<tab title>.html` (sanitised, at most 50 characters, no reserved names), else `<host>-<segment>.html`; link, media and extension-bearing names are unchanged. The protected context is retained for restart/retry, omitted from queue JSON and UI state, and removed after completion or history removal.

## Verification

The real-browser runner loaded the production Chromium code into official Chrome for Testing 153.0.8010.52 with an isolated profile and localhost-only fixture. Its temporary native-host registry value was restored in `finally`. The run observed:

- one explicit capture durably accepted over `chrome.runtime.sendNativeMessage`;
- one HttpOnly cookie available only inside the protected request context;
- one public inbox record containing no signed query, cookie name, or cookie value;
- an exact-origin exclusion that returned `site_excluded` and created no second command.

The retained machine-readable observation is [browser-capture.json](evidence/browser/browser-capture.json). Reproduce it with:

```powershell
pwsh -NoProfile -File extensions/browser/test/run-chromium-runtime.ps1
```

Additional automated coverage includes:

- Node policy/background tests for HTTP-only sources, exact-origin exclusions, filename derivation, redacted extension storage, cookie mapping, and native fallback.
- A framed native-host process test for caller identity, DPAPI ciphertext, durable acknowledgement, deduplication, and unsupported POST rejection.
- Rust bridge tests for malformed IPC limits, URL credentials, reserved/path-escape filenames, cookie scope mismatch, protected-secret recovery, and idempotency conflict.
- Core transfer tests proving an authorized cookie reaches its matching host and does not cross a redirect from `127.0.0.1` to `localhost`.
- Desktop integration proving one protected inbox command becomes one persisted queue job and one correct downloaded file, without the signed query entering queue JSON.

## Current limits

- Explicit capture is the default. Optional automatic mode can hand off browser downloads, but browser observation cannot recover hidden `Authorization` or proxy credentials; sites that depend on them can fail after handoff.
- Version 1 supports replayable GET links, including signed URLs and browser cookies. POST bodies, page-owned blobs, client certificates, proxy credentials, and hidden authorization headers remain in the browser.
- Superseded by FP-056 (below): the host hands each capture to the engine, starting one if needed, and still opens the window.
- Chrome runtime behavior is proven. The Chromium manifest is shared with Edge at the API level, and a distinct Firefox manifest is present, but Edge and Firefox runtime/store testing remain release compatibility gates.
- Native-host manifest installation and browser-specific registry registration are installer responsibilities. The current manifests are templates and the executable is produced by the desktop Rust package; no unsigned development artifact is presented as distributable.
- *Update, 23 September 2026 (FP-036):* the installer now installs host manifests with a relative `path` beside the host, registers them under HKCU for Chrome, Edge and Firefox, ships the unpacked Chromium extension, and removes the three keys on uninstall. Settings reports the registration and guides Load unpacked. See [release readiness](ARCHIVE.md).
- *Update, 29 September 2026 (FP-081):* interactive setup offers a default-off step that opens the shipped extension folder and explains Chrome/Edge's Load unpacked flow. This does not install or enable the extension in the browser; those actions still require the person. Silent and passive setup skip the step, and Settings retains the later setup controls.
- DPAPI protects data for the current Windows user on the current machine. Secret plaintext necessarily exists briefly in extension/native/core process memory while authorized work is prepared. Power-loss durability and hostile same-user process isolation are not claimed.
- A store extension may receive a different ID from the unpacked copy. Both the installed native-host manifest and the host's caller check currently accept only the fixed unpacked Chromium ID; store IDs must be known and tested before a listing directs people to install the extension. Chrome and Edge may use different IDs.

## Store preparation (FP-078, 28 September 2026)

The local ZIP in ignored `work/fp078-store-prep/` has `manifest.json` at its
root and only the Chromium files shipped in the installer (eight at FP-078;
nine since FP-095 added `tokens.css`). The public
[browser privacy page](../user/BROWSER-PRIVACY.md) describes optional automatic
capture, local storage, cookies, and the native host. Policy and background
tests passed. No store item was created or uploaded.

Before offering a store install, obtain the Chrome and Edge item IDs, add both
to the installed host manifest and the host's caller check, and test each
published-store identity end to end. The listings also need publisher accounts,
permission and privacy declarations, screenshots, and store artwork. Chrome's
[key guidance](https://developer.chrome.com/docs/extensions/reference/manifest/key)
and Edge's [native messaging guidance](https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/native-messaging)
explain the ID dependency; Chrome requires a
[privacy policy](https://developer.chrome.com/docs/webstore/program-policies/user-data-faq)
even for locally held user data.

## FP-056: captures reach the engine without the window

Recorded 25 September 2026 on Windows 11 Pro 26200 x64. Code:
`apps/desktop/src-tauri/src/browser_bridge.rs` (`nudge_engine`),
`crates/fetchpath-protocol/src/launch.rs` (`nudge_for_browser`), the
`TakeBrowserCaptures` command and `CapturesTaken` result, and the session's
intake and `take_link_reviews`. Tests:
`apps/desktop/src-tauri/tests/browser_host.rs`, the session's
`a_captured_media_page_goes_to_review_instead_of_the_file_queue`, and the
browser principal in `crates/fetchpath-session/tests/policy.rs`.

| Part | What it does |
|---|---|
| Handoff | The DPAPI inbox stays the durable handoff. After a capture is accepted (or found to be a duplicate), the host connects as the `browser` principal and sends `TakeBrowserCaptures`, which takes the inbox in at once. With no engine, it starts the `fetchpath.exe` beside it, which takes the inbox in before it serves. All of this happens within 3 seconds, before the browser gets its answer; the window is still opened as before |
| Principal | `browser` may send `CreateJob` and `TakeBrowserCaptures`, nothing else; agents may not send the latter |
| Nothing lost | Intake is idempotent by capture id and credential reference. With no engine to start (none installed beside the host, or setup's update hold), the capture waits in the inbox and the next engine takes it in |
| Media pages | A page on a media site is not a file job; it waits for a window's **Add download**. Its capture now stays pending in the inbox until a client takes it with `TakeLinkReviews`, and only then is marked done and its unused cookie envelope deleted. Before, it was marked done at intake and held in memory, so an engine that left before a window opened lost it, and its envelope was never deleted |

### Checks

- `browser_host.rs`, the real host and engine as processes from a folder
  with no desktop app, three passes in a row. With nothing running, a capture
  started the engine and reached the queue within the host's answer, with
  its signed query redacted; the same capture again was answered as a
  duplicate with no second job, and a second capture went to the running
  engine. A host with no engine beside it, and one under the update hold
  (answered in under 2 s, nothing started), left their captures pending until
  the next engine took both in. A media page survived an engine stop, was
  handed out exactly once, and left the inbox empty.
- Session and policy tests as above; `cargo test -p fetchpath-protocol`
  with the schema regenerated (one command, one result).

| Temporary change | Failing test |
|---|---|
| The host does not nudge | `a_capture_reaches_the_queue_…`, `a_media_page_waits_…` |
| Media pages marked done at intake (the old way) | `a_media_page_waits_…`, `a_captured_media_page_goes_to_review_…` |

### Limitations

- The extension gives the host 10 s. If it times out after the host took the
  capture, automatic capture hands the download back to the browser and the
  file can be downloaded twice; the popup history shows `native_host_timeout`.
  A duplicate was preferred to a lost download.
- The host waits up to 3 s for an engine to answer. After that the capture
  still reaches the queue when the engine it started comes up, but a browser
  that ends the host at once could also end an engine it failed to move out
  of its job object.
- Engines from before FP-056 answer `contract.unknown_command`; the host
  takes that as a nudge, and they take the inbox in at their next tick.
- No real-browser run was repeated for this change; the framed host protocol
  the tests drive is the one Chrome uses.

## FP-142 & FP-143: capture reliability, handle isolation, and prompt-free sends

Recorded 25 November 2026 on Windows 11 x64. Code:
`extensions/browser/{policy.js,background.js,popup.html,popup.js}`,
`apps/desktop/src-tauri/src/{browser_bridge.rs,lib.rs}`,
`crates/fetchpath-session/src/engine.rs`, `apps/desktop/src/main.ts`, and
`docs/user/BROWSER-PRIVACY.md`.

- **Prompt-free manual sends & optional per-site cookies (FP-143; the cookie opt-in was replaced in 0.5.1, see Delivered boundary):** Context-menu and popup sends no longer request per-site host permission; they send immediately over native messaging with `cookies: []` unless the site already has host permission. The popup provides an explicit **Share sign-in cookies for `<host>`** toggle for downloads behind a login on a site. Turning automatic capture off revokes the `downloads` permission. Legacy `pendingSend` entries are swept on worker startup.
- **MV3 lifecycle & wake reliability (FP-142):** Context menus are created only on `onInstalled`/`onStartup` via a serialized queue instead of wiped on every service-worker wake; `sendLink` retries once idempotently with the same `capture_id` on non-timeout native-host errors (matching `probe()`), never retries timeouts; `runtime.onMessage` supports both callback `sendResponse` (`return true`) and Promise callers; `pendingAutoCapture` uses memory-only `storage.session` when available and fails closed on invalid/expired timestamps.
- **Cookie, filename, and redaction parity (FP-142):** `policy.filterCookiesForUrl` mirrors `fetchpath-browser-inbox`'s RFC 6265 domain/hostOnly/path/secure/control-char/4096-byte checks and caps at 256 most-specific cookies; `policy.redactUrl` strips username/password/search/hash; automatic capture preserves browser-supplied leaf filenames through `sanitizeFilename`.
- **Native host handle isolation & desktop wake (FP-142):** `browser_bridge::launch_desktop` spawns `fetchpath-desktop.exe` via `CreateProcessW` with `bInheritHandles = 0` so Chrome's native-messaging pipes are never held open by the desktop app (verified by `detached_desktop_launch_does_not_inherit_pipe_handles`), `Command::TakeBrowserCaptures` calls `self.wake()`, `activate_running_window` checks `IsIconic` so maximized windows stay maximized, and browser-sent review links reset stale composer kind state.
- **Verification:** `node --test extensions/browser/test/*.test.mjs` (17/17), `cargo test -p fetchpath-desktop --lib --test browser_host --locked` (14/14), `cargo test -p fetchpath-session --locked browser_` (5/5), `cargo clippy --workspace --all-targets --locked -- -D warnings`, `node tools/tests.mjs` (114/114), independent strong boundary reviews + repair rechecks PASS for both FP-142 and FP-143.
