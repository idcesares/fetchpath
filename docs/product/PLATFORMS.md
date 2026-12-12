# Other desktop platforms and mobile

FP-025, scoped 28 September 2026 (portability surface refreshed 11 December 2026 for Engine 2.0 / 0.5.x). Fetchpath is supported on Windows 11 x64 only. `fetchpath-relay` is Linux-portable, and the headless engine and command line build and pass their tests on Ubuntu CI (`FP-133`); that is not yet a supported Linux release.
This page says what would have to be built and shown before any other
platform is claimed. It is scope, not a plan with dates, and nothing here is
supported until its evidence exists.

## What already travels

The engine core is portable Rust with no Windows call in its logic: `fetchpath-core`
(transfers, checkpoints, publication), `fetchpath-http` (pure-Rust `hyper`/`h2`/`h3`/`quinn`/`rustls` default plus static `libcurl` fallback), `fetchpath-cache`, `fetchpath-metalink`, `fetchpath-relay` (already built and tested on Linux), the protocol types and schema, the
session (SQLite WAL queue, rules, policy, ledger), and `adapters/providers`. The desktop
interface is web technology inside Tauri 2, which also targets macOS and
Linux. The engine crates, the session and the command line are compiled, tested and linted on Ubuntu in CI (`FP-133`); the desktop and the helpers are not.

## What is Windows-only today

| Area | Where | What another platform needs |
| --- | --- | --- |
| Engine transport | `fetchpath-protocol/src/pipe` (named pipe, owner SID, DACL); Linux done (`pipe/unix.rs`, `FP-133`) | macOS: the same socket with `getpeereid` |
| Secret sealing | `adapters/lan/src/protect.rs` (`OsProtector`: DPAPI on Windows; on Linux AES-256-GCM under a random key held in the Secret Service via `secret-service` 6 over `zbus`, `FP-132`), `fetchpath-browser-inbox` (DPAPI only) | macOS Keychain; the browser-inbox sealer on Linux |
| Launch, single owner, sign-in start | `launch.rs`, `engine/signin.rs` (Run key); Linux launch and single owner done (`FP-133`) | launchd user agent; systemd user unit or XDG autostart for the sign-in start |
| Setup | NSIS hooks, PATH editing, per-user install, upgrade hold | `.dmg` with notarization; AppImage, `.deb`/`.rpm` or Flatpak, each with its own upgrade and uninstall story, and the engine stopped safely across them |
| Browser host registration | HKCU `NativeMessagingHosts` keys | JSON manifests in each browser's per-user directory, per platform |
| Folders and time | Known Folder for Downloads, `SYSTEMTIME`, `%APPDATA%`/`%LOCALAPPDATA%`; Linux uses the XDG state home, `XDG_DOWNLOAD_DIR` and `localtime_r` (`FP-133`) | `~/Library` on macOS |
| File publication & staging | create-only fence, Windows reserved names, ADS colon (`:fetchpath.credentialed` provenance marker), `FSCTL_SET_SPARSE` staging | The fence on `link`/`renameat2(RENAME_NOREPLACE)`/`renamex_np`; xattr equivalent for credentialed provenance (or hash-only fallback); POSIX sparse files; different forbidden names; case-sensitive file systems |
| Media helpers | pinned `yt-dlp.exe`, ffmpeg Windows build, no console window | Pinned per-platform builds with their publishers' checksums; Gatekeeper quarantine on macOS |
| Accessibility checks | UI Automation harnesses | VoiceOver and AT-SPI walkthroughs, recorded |
| Code signing | Authenticode hook (inert) | Apple Developer ID and notarization are effectively required on macOS |

Linux sealing (`FP-132`, 11 December 2026). The LAN identity seed and relay enrollment key are sealed with a 256-bit wrapping key stored in the default Secret Service collection; unsealing tries every stored Fetchpath key, so two racing first runs that each stored one stay readable. With no keyring it refuses and nothing is written; a locked keyring is refused (`PermissionDenied`) rather than prompted, so a headless engine never waits on an unlock dialog. Verified on Ubuntu (WSL2, Rust 1.100.1): clippy and `fetchpath-lan` tests, and the ignored `live_secret_service` test against gnome-keyring unlocked (round trip, stable identity reload), locked (refused in under 1 s) and absent (refused, no file). Limits: a Secret Service that demands confirmation when the first key is created (for example KeePassXC's access dialog) blocks until answered; setup and the desktop are still Windows-only.

Headless Linux engine (`FP-133`, 11 December 2026). `fetchpath engine`, the command line, the TUI and `fetchpath mcp` build on Linux x64. The engine listens on a Unix socket in `$XDG_STATE_HOME/fetchpath/run` (else `~/.local/state/fetchpath/run`): the folders are 0700 and checked for owner and mode when the engine starts (a client checks the secret), the socket, endpoint record and secret are 0600, and a peer whose `SO_PEERCRED` user differs from the engine's is dropped before the unchanged secret handshake. One engine owns the queue through a `flock` on `instance.lock`. Destinations are full paths from `/` with plain names: no `..`, no backslash, no control, reordering or line-breaking characters; Windows' reserved names and stream colons apply on Windows only. The disk reserve measures the file system with `statvfs`. Evidence: Ubuntu CI ([first green run](https://github.com/idcesares/fetchpath/actions/runs/48923137628), 12 December 2026) runs the storage, core, protocol, LAN, session and CLI tests and clippy with `-D warnings`, among them the socket tests (another user's peer, a shared run folder, a forged endpoint, a readable secret) and the share-relay loopback. Manually on WSL2: a cold `fetchpath list` starts the engine in 0.3 s without holding a pipe, a second engine says it is already running, another user cannot enter the run folder, and root's connection is closed before any byte. Limits: share links are refused (`share.unsupported`) because Linux has no lock that keeps a file's bytes fixed while its link lives; the credentialed-provenance marker is hash-only; the browser host, media and torrent helpers, the sign-in start, keeping the computer awake, the hidden password prompt (use `--password-stdin`) and opening the web UI are not available; pairing and the relay key need a Secret Service keyring (`FP-132`), so the LAN engine tests run on Windows only; TUI rendering and rules-parsing tests, the 0.1.0 Windows fixtures and DPAPI browser tests run on Windows only.

## Evidence before a claim, per platform

Each platform is its own release gate, with the acceptance matrix re-run on
it: install, first download, pause and resume across restarts, upgrade with a
persisted queue and a running engine, uninstall with data kept or removed as
asked, browser capture, the command line and MCP, and accessibility with that
platform's screen reader. A clean-machine run like the Windows Sandbox one
comes first. Until a platform passes its gate, the README says Windows only.

Suggested order, by cost: **Linux x64** (open tooling, Tauri support,
engine code runs as is once the transport, sealing and publication fence are
ported), then **macOS**, whose signing and notarization are the long pole,
then **Windows ARM64** (deferred by decision until its native, helper and
installer path is tested; the code is portable but the helpers and the
installer are not yet built for it).

## Mobile is a separate product

A phone does not keep a per-user engine running: the operating system decides
when an app runs. On iOS, long transfers belong to background `URLSession`,
which owns the connection and hands back a finished file; on Android, a
foreground service with its notification, or `WorkManager` with constraints.
Neither allows the command line, a named engine, MCP agents or LAN serving in
the same form. What could be shared is the core as a library: checkpoint and
verification logic, the protocol types, the cache's trust model. A mobile
Fetchpath would be designed from its lifecycle outward and gated on its own
evidence (backgrounding, OS kills, metered networks, battery), not ported.

## Decisions this needs from the person

Whether any other platform is wanted at all, which first, and whether paid
signing (Apple Developer Program, an Authenticode certificate) is acceptable.
None of it is started until then.
