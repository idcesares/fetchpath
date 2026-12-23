# Changelog

## 0.5.3 (23 December 2026)

### Browser downloads

- Set up the unpacked Chrome extension from Fetchpath settings. Check the
  connection there and reload the extension after a desktop update.
- Optionally send eligible downloads to Fetchpath automatically. Chrome keeps
  the original paused while Fetchpath works and can resume it if Fetchpath
  is unavailable or the transfer fails. Keep one download, specific file
  types or an entire site in the browser.

### Social posts and media

- Choose loaded photos and videos from supported posts, including mixed
  Instagram carousels. Fetchpath keeps the selected slide and checks the
  image format before naming Instagram photos.
- See clearer explanations when a media provider requires verification.
  Fetchpath discards outdated inspection results when you change the link.
  YouTube account credentials stay out of the media helper.

## 0.5.2 (21 December 2026)

### Maintenance

- Updated the HTTP, TLS and MCP libraries used by the engine and command line,
  refreshed third-party notices and updated Vite for the desktop and web builds.
- Stabilized the approval and HTTP scheduler tests and updated the FTPS test
  server for the new TLS library.

## 0.5.1 (13 December 2026)

### Added

- Public Hugging Face files you add yourself can use the Hub's own Xet storage,
  fetching parts in parallel and checking them with SHA-256. Agent and browser
  downloads still use pinned HTTP.
- The browser extension can send images (**Send image to Fetchpath**), and
  shows its version in the popup.
- **Add download** checks a pasted link by itself and shows the file's type,
  size and the name the server gives it.
- The engine and command line run on Linux x64 when built from source. There
  is no Linux package yet, and creating share links stays Windows-only.

### Changed

- **Browser extension: cookies are now included by default.** What you send to
  Fetchpath includes the cookies your browser has for that address, including
  sign-in cookies, so signed-in downloads work. Before, this was off until you
  turned it on for a site. The extension has access to all websites once
  loaded. To block Fetchpath on a website, turn off **Allow
  Fetchpath on** that website in the popup. See the
  [extension privacy page](docs/user/BROWSER-PRIVACY.md).
- The extension no longer runs in private windows.
- Blocking a website now also covers what you send from its pages.
  **Exclude this site** and **Allow this site** moved from the right-click menu
  to that popup switch.
- Updated Tauri to 2.13, the MCP library (rmcp) to 3.12.1 and other
  dependencies.

### Fixed

- Large downloads over HTTP/2 are faster again on fast, distant connections;
  0.5.0 had slowed them down.
- Cancelling a download now removes its hidden partial files. Pausing keeps
  them, so it can still resume.

### Security

- Updated russh to 0.65.4, which brings the patched rsa 0.10.0
  (RUSTSEC-2023-0071) and rejects a server host key or signature that is not of
  the negotiated algorithm. SFTP sign-in with an RSA private key stays disabled.
- Updated serde_json to 1.0.157 (RUSTSEC-2026-0649, 0650, 0659), p521 to 0.14.1
  (RUSTSEC-2026-0662) and curve25519-dalek to 5.1.0 (RUSTSEC-2026-0620). No
  Fetchpath use of the affected paths was found; P-521 SSH keys do not need
  replacing because of how Fetchpath used them.
- Corrected the bundled libcurl and zlib versions in the third-party notices.

### Upgrade notes

- After updating, reload the extension on your browser's extensions page so it
  picks up the new version. From then on it includes your cookies by default, as
  described above.

## 0.5.0 (28 November 2026)

### Added

- Engine 2.0: one download can use several mirrors, or a local `.meta4` or
  `.metalink` file, with integrity checks before the file is published.
- FTP, FTPS and SFTP downloads from the CLI and desktop. FTPS checks the server
  certificate, SFTP requires a trusted `known_hosts` file, and passwords are
  read from a hidden prompt or standard input, never from arguments or URLs.
- Per-download priority, rate limit and scheduled start (`fetchpath policy`,
  and the desktop download details).
- HTTP/3 where the server offers it, falling back to HTTP/2 or HTTP/1.1.
- Share a file by link: a share server with single-use link tickets, Tunnel
  mode and a guided setup in Settings. The download page is restyled and the
  link QR code can be saved as an image.
- Relay mode: share through your own `fetchpath-relay` on a VPS (CLI
  `fetchpath share relay URL`, key on stdin; also in desktop Settings). The
  relay stores no files and accepts links only from engines holding your
  enrollment key. Not yet tested on a real VPS with a phone on mobile data.

### Changed

- The queue is stored in SQLite (`queue-v1.sqlite3`) instead of
  `queue-v1.json`, so large queues save faster and a crash cannot leave a
  half-written file.
- Faster resumes and less disk work: interrupted downloads keep a record of
  finished byte ranges, and each file is hashed once.
- Pinned Hugging Face files report how they arrived (`Pinned HTTP` or `Xet`).
  This release does not yet read the Hub's live Xet format, so Hub downloads
  use pinned HTTP with SHA-256 verification.
- Desktop queue: rows sit on a 4px grid, labels are sentence case, the active
  filter has an underline, and the browser and media tool setup states have an
  icon as well as text.
- Updated Tauri to 2.12, rustls 0.23.46, russh 0.65.1 and pageant 0.2.5.

### Security

- Updated the MCP server library (rmcp 3.9.0) and the QUIC, certificate
  verification, zlib, URL and cookie libraries to clear 14 RustSec advisories.
  The two that remain (rsa, ringbuf) are assessed in the release record.

### Upgrade notes

- The first 0.5.0 start moves the 0.4.x JSON queue into SQLite. A 0.4.x
  build cannot read the migrated queue, so keep a copy of the data folder
  before upgrading if you may go back.
- Changing the relay address, port, mode or key turns sharing off and revokes
  existing links.

## 0.4.1 (25 October 2026)

### Security

- Updated the SFTP library (russh 0.64.1) to include two upstream fixes.
- Updated the desktop build tooling (vite 8.3.4) to clear six advisories in its
  development server. The installed app does not ship it.
- Routine updates of tokio, hyper-util, uuid and toml_edit.

### Upgrade notes

- No data or protocol change. 0.4.0 and 0.4.1 read each other's queue.

## 0.4.0 (19 October 2026)

### Added

- Connect Codex or Claude Code after install in Settings > AI agents.
- Headless install for remote PCs and agents: `tools/install/install.ps1`
  (checksum verified; `-Components`, `-AgentHosts`, `-MediaTools`).
- Disk reserve: a **No limit** option (`fetchpath settings disk-reserve-bytes
  off`; `auto` and sizes such as `10GB` now work from the command line).

### Changed

- A full drive is reported as `storage.disk_full` with a plain message, and the
  download waits instead of being retried until space is freed.
- The first-run banner no longer asks for media tools that are already found.
- A page sent from the browser is saved with a readable `.html` name taken from
  its title instead of an extensionless file.
- Sending a page from the popup survives the browser's site permission prompt,
  shows why a send failed, and no longer waits on the connection check.
- Browser capture hands a download back to the browser on any failure or a
  silent host.
- An agent's job is held for your approval if its folder no longer lies inside
  the agent's granted folders when it starts.
- The web UI sends stricter response headers.

### Upgrade notes

- 0.3.0 can still open a queue written by 0.4.0.

## 0.3.0 (9 October 2026)

### Added

- Web UI: the queue in a browser on this computer, at `fetchpath.localhost`.
  Off by default; turn it on in Settings and use **Open in browser** there or
  in the tray, or `fetchpath web open`. A browser can view, add, pause,
  resume, cancel, retry and remove downloads; approvals and link, folder and
  checksum changes stay in the desktop. Browser sign-ins end when the engine
  stops, and **Sign out all browsers** ends them at once. It is not reachable
  from your network.
- Tray: **Start engine** restarts a stopped engine, and **Close desktop, tray
  and engine** stops the engine before closing.
- **Connect Chrome** and **Connect Edge** in Settings open the browser's
  extensions page and the extension folder and copy its path; setup's finish
  page offers to start that step when browser integration is installed.

### Fixed

- Closing the window hides it in the tray again after Fetchpath was launched
  a second time.
- A link sent from the browser while the window was hidden shows as soon as
  the window comes back.

### Upgrade notes

- 0.2.0 cannot open a queue that holds a download added from a browser, so
  going back to 0.2.0 after using the web UI to add downloads is not supported.

### Limits and release status

Published on 9 October 2026 as [v0.3.0](https://github.com/idcesares/fetchpath/releases/tag/v0.3.0); see the [release gate](docs/development/RELEASE-CANDIDATE.md).
Windows 11 x64 only, unsigned. The web UI is for this computer only; there is
no LAN, remote hub or remote control. Earlier limits of 0.2.0 still hold.

## 0.2.0 (4 October 2026)

### Added

- Torrent and magnet downloads in the shared queue, from the desktop,
  terminal and command line. A new folder is chosen in your default or
  rule-selected download folder. Peer discovery is on for a person;
  uploading requires a separate choice.
- A consistent new appearance for the desktop, terminal and browser extension,
  with settings grouped by purpose.
- Full and Custom installation, component changes and repair: choose the
  desktop, terminal, AI agent support, browser integration and torrent helper.
  Video and audio tools remain an optional, separate download.
- Guided Codex and Claude Code connections, selected explicitly in setup or
  with `fetchpath agent-setup`. Upgrade and repair maintain owned connections;
  uninstall and component removal clean them up while preserving edited entries.
  Registration grants no download access.
- Instance naming and identity checks, tray status, optional **Always on**
  with Windows sign-in start and keeping the computer awake during downloads.
- Automatic mode for an agent within its granted folders; size, hourly and
  torrent discovery approvals can be relaxed explicitly. Upload, credentials
  and downloads outside those folders keep their restrictions.
- Disk-space reserve and waiting for space, plus seven-day expiry of unanswered
  agent approval requests.

### Fixed

- HTTP transfers reuse connections and schedule work without waiting for
  fixed rounds; engine commands and completed transfers wake scheduling promptly.
  No Internet speed claim is made.
- Torrent retry and publication checks keep staged data tied to its source;
  the packaged helper runs without a separately installed Visual C++ runtime.
- Withdrawn approval requests stay ended after restart. Uninstall offers
  explicit application-data deletion and always keeps downloaded files.

### Limits and release status

Published on 4 October 2026 as [v0.2.0](https://github.com/idcesares/fetchpath/releases/tag/v0.2.0).
Windows 11 x64 only, unsigned; no HTTP/3 or remote hub. Torrents have no pause,
per-file selection or seeding after completion. No named media website is
promised. Claude Code's current model-driven download test is owner-deferred;
guest sign-out/sign-in recovery passed; physical reboot and sudden power loss remain untested.

## 0.1.0 (28 September 2026)

The first public release of Fetchpath, for Windows 11 on x64.

### Desktop app

- A download list with search, filters, batch adding, scheduled start times,
  and recovery after a restart.
- Pause and resume for file downloads, including across restarts, with a
  fresh start instead of a mixed file when the source has changed.
- Progress, speed and time left from what the source actually states.
- Optional SHA-256 check against a publisher's checksum; a mismatch saves
  nothing.
- Video and audio downloads with quality selection, using `yt-dlp` and
  `ffmpeg`, which Fetchpath sets up from pinned, checksum-verified releases.
- Add download tells a file from a video on its own; a switch overrides it.
- A details window per download with its speed over time, which parts of the
  file have arrived and, for a segmented transfer, each range in flight.
- Browser capture from Chrome and Edge through the included extension, with a
  toolbar button that shows the connection and sends the current page; a sent
  link reaches the list even with the window closed.
- Settings for concurrency, default folder, automatic retry of connection
  problems, AI agents' access, window behaviour and appearance, plus an
  optional Power mode.
- Full keyboard operation and screen reader support.

### Engine

- One per-user background engine, `fetchpath engine`, owns the list,
  history, settings and rules. It starts when a client needs it and stops
  about a minute after the last download and client finish. The desktop,
  command line, terminal, browser connection and agents are all its clients,
  so closing any of them never stops a download.
- A list written by a newer Fetchpath is kept rather than discarded.

### Command line and terminal

- `fetchpath download` with folder destinations, progress, `--sha256`,
  `--json` and documented exit codes, installed and added to your PATH. It
  needs no Visual C++ redistributable.
- The whole queue from the command line: `add`, `batch`, `ls`, `show`,
  `pause`, `resume`, `cancel`, `retry`, `rm`, `watch`, `history`,
  `inspect`, `settings`, `folder` and `engine`, each with `--json`.
- `fetchpath` on its own opens the interactive terminal: a live panel above
  a prompt, a card before each download starts, batches, name conflicts,
  checksums, a full-screen dashboard with speed graph and connections, and a
  plain mode for screen readers.
- Themes (including high contrast), glyphs, density, keys and aliases in
  `cli.toml`.
- `fetchpath tools` sets up the video and audio programs from the terminal.

### Cache, Hugging Face and paired computers

- Files that matched a checksum are kept in a bounded cache; the same file
  again is copied from it and checked, without the network. Settings and
  the terminal show its size, set its limit and clear it.
- Hugging Face links download a public repository's files from one pinned
  commit, each checked against the checksum Hugging Face states, from the
  window, the command line and agents.
- Pair your own computers with a one-time code and compare fingerprints.
  When a paired computer on the same network is sharing, a download with a
  checksum asks it first and checks what it gives. Sharing is off by
  default and never covers links that needed a sign-in.

### Rules

- Rules by site, file type or size choose the folder, video quality, a
  required checksum and the connection limit, for downloads from the window,
  the browser, the command line and agents. Settings lists, adds, removes
  and tests them; Add download names the rule that decides and proposes its
  folder; `fetchpath rules test` says which rule decides and why.

### AI agents

- `fetchpath mcp` serves Fetchpath to agent hosts over the Model Context
  Protocol. Agents download into the folders you grant, within a size and
  hourly limit; anything else waits for **Approve** or **Deny** in the
  window, the terminal or `fetchpath approve`. Agents never send
  credentials, replace files or change settings, rules or sharing, and
  text from web pages reaches them marked as untrusted.
- Settings and `fetchpath agents` show and change each agent's access.

### Installer

- Per-user install with no administrator rights; upgrades keep your list.
- Setup stops the engine safely before an upgrade or uninstall and keeps it
  from restarting until setup finishes.
- Uninstall asks before removing your list and settings, and never removes
  downloaded files. Your PATH is restored exactly as it was.

### Known limitations

- x64 only; ARM64 isn't supported.
- Not code-signed; SmartScreen warns on first run, and where Smart App
  Control is on, Windows blocks the installer.
- HTTP and HTTPS only in the app. HTTP/3 isn't available in this build.
- Video and audio downloads can't be paused.
- The browser extension loads in developer mode; Firefox isn't supported.
- The protection against agents assumes no malicious program already runs
  as you.
- Paired computers find each other only on one local network.
- Hugging Face downloads work with public repositories only.
- No speed claim is made.
