# Fetchpath browser extension

The browser extension offers an explicit **Send link to Fetchpath** context-menu action. Once enabled in the popup, automatic capture pauses eligible originals until Fetchpath reports the outcome. A rejected handoff or a final transfer failure returns the original to Chrome. Unsupported requests, blocked sites, file exclusions and a one-time bypass stay in the browser.

Manual sends (**Send link**, **Send page**, **Send video**, and the popup button) send immediately with the applicable cookies, unless the origin is blocked in the popup. Cookies are filtered to RFC 6265 scope and sent only through native messaging; they are left out when the browser withholds site access. The Windows host independently validates their domain/path/secure scope, protects the source URL, referrer, and cookie records with current-user DPAPI, commits a durable idempotent inbox record, and only then acknowledges. Routine extension events and inbox JSON contain a query-free, credential-free URL and cookie count, never cookie names, values, or signed query values.

`manifest.chromium.json` has the fixed unpacked-extension key expected by the native host and covers Chrome and Edge API behavior. `manifest.firefox.json` carries Firefox's distinct add-on identity and background declaration. The installer materializes the native-host manifests beside `fetchpath-browser-host.exe` and registers them for each browser.

The [privacy disclosure](../../docs/user/BROWSER-PRIVACY.md) describes the
extension's local data use. A store package can be assembled from the nine
Chromium files shipped in the installer, with `manifest.chromium.json` renamed
to `manifest.json` at the ZIP root. A store upload can assign a different ID:
before a store install is offered, the published Chrome and Edge IDs must be
added to both the installed native-host manifest and the host's caller check,
then verified in each browser. The fixed unpacked ID remains for unpacked
installs.

The manifest permissions match current features: `contextMenus` adds explicit
send actions; `cookies` with HTTP/HTTPS host access
(required since 0.5.1) reads the cookies for a sent address;
`nativeMessaging` sends captures to the installed app; `storage` keeps local
settings and recent redacted results; `activeTab` lets the popup use the page
the person opened it on. `scripting` runs the on-demand top-frame post picker
for recognized publications (FP-169). The picker returns loaded file choices
to the popup and routes selections through the embedded-media cookie policy.
Chrome requests optional `downloads` and `webRequest` access when automatic
capture is turned on. It matches recent GET responses locally without asking
for request headers or bodies. Turning automatic capture off releases the
permissions once pending handoffs settle.

Run the policy and native tests from the repository root:

```powershell
node --test extensions/browser/test/*.test.mjs
cargo test -p fetchpath-desktop --locked
```

The real Chromium check uses the cached official Chrome for Testing build from FP-006, an isolated profile, a temporary current-user native-host registration that is restored in `finally`, and localhost-only fixtures:

```powershell
pwsh -NoProfile -File extensions/browser/test/run-chromium-runtime.ps1
```
