# Release record

## 0.5.3 (FP-174)

**Published 23 December 2026** as [v0.5.3](https://github.com/idcesares/fetchpath/releases/tag/v0.5.3)
from `32d67f4` ([PR #95](https://github.com/idcesares/fetchpath/pull/95)).
This release combines the [browser integration](BROWSER-CAPTURE.md) and
[media diagnostics](MEDIA-INTEGRATION.md) changes from FP-169 through
FP-173 with the 0.5.2 dependency updates.

[Windows and Linux CI](https://github.com/idcesares/fetchpath/actions/runs/51245476089)
passed at `0c03510`. The merge and tag have the same source tree. All 142
local repository tests passed, including the binary import and native host
checks. The desktop smoke and Windows Sandbox clean installation and upgrade
from the published 0.5.2 passed. The lifecycle checks covered downloads,
component updates, uninstall and data preservation.

Both published files matched the local files byte for byte. The unsigned
Windows x64 installer matched both Sandbox reports.
Installer SHA-256 `6efda1ae76e492766dc0e81510308a408d050372d208e6eaed3356460ddcd29e`.

## 0.5.2 (FP-168)

**Published 21 December 2026** as [v0.5.2](https://github.com/idcesares/fetchpath/releases/tag/v0.5.2)
from `590baf5` ([PR #94](https://github.com/idcesares/fetchpath/pull/94)).
The installer uses Tauri CLI 2.12.4 pending the template port in FP-167.
TypeScript 7 and the librqbit 9.1 family are separate upgrades.
The approval regression schedules the original job so connection retries cannot
race cancellation. It requires fresh approval after the agent replaces the URL.
The scheduler fixture keeps the origin constrained through the two-second probe
grace period. The FTPS fixture now selects its existing TLS provider explicitly.

[Windows and Linux CI](https://github.com/idcesares/fetchpath/actions/runs/50846207645)
passed at `20b07f7`, whose tree matches the merge. Windows ran 116 repository
tests. The six release binary import checks skipped in CI passed locally.
The desktop smoke and Windows Sandbox clean install and upgrade from 0.5.1
passed, including downloads, component update, uninstall and data retention.

The unsigned installer was built at `6c937d5`. Only tests and documentation
changed before the merge. Both downloaded assets matched the tested files.
Installer SHA-256 `9c41fd91588a04d8ff15fb97336942619a08625f857d004692bc7223f6ec6e58`.

## 0.5.1

**Published 13 December 2026** as [`v0.5.1`](https://github.com/idcesares/fetchpath/releases/tag/v0.5.1) from `f18a79e`, unsigned. Installer `Fetchpath_0.5.1_x64-setup.exe` (13.81 MiB), SHA-256 `6f2d7350f2e1f0b0c1a426b70088b88202f18fbaf6b5417ec1aeec5271e94bb1`; the downloaded asset is byte-identical to the tested build. Contents are in the [changelog](../../CHANGELOG.md).

- **Checks at `f18a79e`:** CI passed on both jobs. Locally: fmt, strict workspace clippy, 967 Rust tests, 122 repository tests, notices, and `cargo audit` (only `ringbuf` and `chrono`, below). The desktop smoke passed on the release binaries, and the Chromium runtime test on Chrome 159.
- **Windows Sandbox:** clean install, downloads, quiet component update and uninstall passed ([evidence](evidence/windows/sandbox-lifecycle.json)), and so did installing over the published 0.5.0.
- **Owner decision (13 December 2026):** the browser extension includes cookies by default. The strong review's bounds on it are in [BROWSER-CAPTURE.md](BROWSER-CAPTURE.md#delivered-boundary).
- **Not run:** the release was not installed on the owner's PC; no accessibility pass, no Firefox or Edge run, no live signed-in website, no installed downgrade. The limits of 0.5.0 below still hold except Hub Xet and cancel cleanup, which 0.5.1 delivers.

## 0.5.0 (FP-159, FP-162)

Assessed 28 November 2026 at `951a061` (FP-157 CLI and FP-158 desktop on top of FP-156), with the FP-160 Hub fixes at `f2f4cea`. **Published 29 November 2026** as `v0.5.0` from merge commit `e462cd1` after the owner checked the Engine 2.0 window and agent registration on this PC and accepted an unsigned build (no code-signing certificate exists). Installer `Fetchpath_0.5.0_x64-setup.exe`, SHA-256 `b30f1315b0c062563984ebfad7c2b77e0c74cf1d6095fa7e942ed743e54e97fd` (unsigned; the hash checks bytes, not the publisher); the downloaded asset matched `SHA256SUMS.txt`, and the same file is installed on this PC. The Sandbox clean install and `cargo audit` passed after the dependency updates below; CI passed at `72b8684`. Live Hub Xet (`FP-161`) was deferred from `0.5.0` and landed on `main` on 8 December 2026 ([ENGINE-REDESIGN.md](ENGINE-REDESIGN.md#fp-161-live-hub-xet-reconstruction-8-december-2026)). Older release gates (`0.4.0`, `0.4.1`) are archived at tag `v0.4.1` ([ARCHIVE.md](ARCHIVE.md)).

**Local candidate (FP-162).** Versions bumped to 0.5.0 and the full local gate passed: fmt, strict workspace clippy, `cargo test --workspace --locked --no-fail-fast` without `fetchpath-session` (685 passed, 0 failed, 8 ignored), `fetchpath-session` serially (all passed), `node tools/tests.mjs` (114 passed) and the notices check (regenerated: the M20 dependencies such as h3, SQLite and brotli had never been added). The `a_resume_of_a_large_remainder_uses_ranges` fixture now paces its server like its sibling test, because an unpaced loopback remainder could finish on one lane before the controller widened. `pnpm release` built the unsigned `Fetchpath_0.5.0_x64-setup.exe` (13.65 MiB), local build SHA-256 `d5e7ddd7671a07db05d28bdc301f6479240b28309a58cbd00ea3a2e5f7b8cfec`; this hash identifies the local bytes only and is not a release asset. Installed silently over the owner's 0.4.1 on this PC after copying `%APPDATA%\app.fetchpath.desktop` to `app.fetchpath.desktop.backup-0.4.1-20261128` (verified identical): the CLI reports 0.5.0, installed binaries match the build (the desktop differs only in Tauri's 3-byte bundle-type marker), the 11-job JSON queue migrated to `queue-v1.sqlite3` with `*.pre-sqlite` copies and the downgrade stub, and the desktop opened and connected to the engine. No download was run through the installed copy, to keep the owner's queue clean.

**Security update and rebuild.** `cargo audit` (cargo-audit 0.23.0, RustSec database `3eebb903`) found 16 vulnerabilities. Semver-compatible lockfile updates cleared 14: cookie 0.18.3, crypto-bigint 0.7.11, ctutils 0.4.8, libz-sys 1.1.33, quinn-proto 0.11.19, quinn-udp 0.5.16, rmcp 3.9.0 (the lowest fixed version; 3.12 would add five crates), rustls-webpki 0.103.17, url 2.5.9, webpki-root-certs 1.0.12 and rustix 1.1.6; no crate was added. After the update: strict workspace clippy passed, `cargo test --workspace --locked --no-fail-fast` without `fetchpath-session` 685 passed, 0 failed, 8 ignored, `fetchpath-session` serially passed, and the notices were regenerated. The rebuilt unsigned installer (13.69 MiB) has local SHA-256 `73a19dfe6b79c762a479afee23fdaf1d057772759bc3af741e2cbc810b0f4703`, identifying the local bytes only. `sandbox-lifecycle.ps1` passed with it in Windows Sandbox (guest 10.0.26100): default Full install, CLI download, `/UPDATE /COMPONENTS=cli` keeping Full, desktop download matching the CLI bytes, and uninstall removing the folder, PATH entry and native host keys while keeping data ([evidence](evidence/windows/sandbox-lifecycle.json)). The first run on the earlier build failed in the harness: `Open-Popup` acted on the Add button before the first-launch window was ready; it now retries with the window in front, as `Invoke-Control` does.

**Evidence that holds (details in [ENGINE-REDESIGN.md](ENGINE-REDESIGN.md)).** Post-WAL loopback pairs verified (engine overhead +59 ms `unshaped`, +83 ms `no-etag`). Live HTTP/3 negotiated to two public hosts with fallbacks to h2 and HTTP/1.1 on others; live bad-certificate refusals. Live FTP, FTPS and SFTP outputs verified, with host-key and CA refusals. Controlled H3, blocked-UDP and FTP-family fixtures passed. `fetchpath-session` tests (legacy JSON to SQLite migration, read-only future versions, rollback) passed, and the process-kill resume passed on SQLite.

**Limits and items not run for 0.5.0 (accepted for release).**

1. **Hub Xet in `0.5.0` (deferred at release; implemented on `main` in `FP-161`).** In the published `0.5.0` binary, live pinned Hub jobs fall back to `pinned_http` (SHA-256 verified, correct bytes). Live Xet CAS xorb reconstruction landed on `main` in `FP-161` on 8 December 2026 for the next release.
2. **Additional Sandbox harnesses.** Clean install, `/UPDATE /COMPONENTS=cli`, desktop download, and uninstall keeping data passed in Windows Sandbox ([evidence](evidence/windows/sandbox-lifecycle.json)); upgrade over `0.4.1` with SQLite queue migration passed on this PC. The other Sandbox harnesses (agent installer, sign-in, packaging upgrade) were not re-run for `0.5.0`.
3. **Downgrade from `0.5.0` to `0.4.x`.** Guarded by the migration stub in unit tests; exercising an installed downgrade was waived by the owner for `0.5.0` (28 November 2026).
4. **Live blocked-UDP fallback** was not forced on the real network (controlled fixture only); `speed.cloudflare.com` fell back with `http3_udp_blocked_fallback` while UDP worked to other hosts. Live H3 ran through `fetchpath-http-bench`, not an engine job.
5. **Not run for `0.5.0`:** a desktop accessibility harness pass on the new Engine 2.0 views. Power-loss durability (`FP-077`) remains an accepted limit (A04, waived 24 October 2026).
6. **Speed claims.** Loopback overhead did not improve as a ratio against `FP-148` (x1.26 and x1.33 against x1.16 and x1.37, noisy). No Internet speed advantage is claimed.

**CI fix after the build.** CI on PR #78 found that an FTP or SFTP download paused after its last byte but before completion kept only the last periodic checkpoint, so Resume could start again from byte 0 (the SHA-256 still matched; nothing mixed). The compatibility transfer now commits every written byte on that pause; an independent strong review approved it. A pause that arrives while the final hash is joining can still fall back to the last periodic checkpoint (at most about 1 s of transfer). The 73a19dfe installer predates this fix, so the release build must come from the final commit.

**Retry fix after the reinstall.** Checking the installed build found that a failed automatic retry kept its retry time (an FP-150 regression): the job read as "retrying" with a past time, no further retry ran, and `fetchpath add --wait` never returned. `reconcile_locked` now drops any retry time not still ahead on a scheduled record, whether or not automatic retry is on; a strong review and a repair recheck approved it.

**Installed check at `72b8684`.** CI passed on PR #78. The installer built from it (local SHA-256 `5553caccd1bd7fe8c6eaff787c64db3e007e981aba92fd24f3a569811c10fea4`, local bytes only) installed silently over the candidate on this PC. Through the installed CLI: `add --wait` to a refusing FTP server ended with the error after the three automatic attempts (106 s); a job left "retrying" by the earlier build was retried and then read as failed; a 1 GiB HTTPS download paused at 7 % and resumed from there (18 % 15 s later); `--at +2m` scheduled; `list`, `show` and `cancel` worked. The OVH and Cloudflare speed hosts answered 429 and 403 during the pass, so Hetzner was used. With C: below the automatic reserve (5 % of 476 GB) every job correctly waited for space until build output was cleaned.

**Known limit in 0.5.0 (fixed on `main` by `FP-165`).** In the published `0.5.0` binary, Cancel kept the hidden-named staging pair (`.fetchpath-*.part` and its checkpoint) beside the destination; `FP-165` now removes staging and checkpoint files on `retain_partial: false` cancellation while keeping `Pause` recoverable. A running job removes them once its transfer stops, including a remove request that arrives after a retaining stop (pause, disk reserve, size stop) already began; an inactive job is cleaned only when it ends `cancelled` and no other non-cancelled, non-completed job targets the same destination, so a `needs_source` or retryable `failed` job keeps its partial data. Published destinations are never touched (the request loses the publication race and returns `too_late`). Verified by core, storage and session tests and an independent strong review (2 blockers fixed, bounded recheck resolved). Known limit: a cancel landing between a pause's worker join and its relock can still be overridden by that pause (pre-existing race).

**Next actions.** Signing waits for a certificate: set `FETCHPATH_SIGN_THUMBPRINT` for a later release (docs/development/WINDOWS-PACKAGING.md).

## Dependency advisories

Re-run for 0.5.0 with cargo-audit 0.23.0, RustSec database revision
`3eebb903ba6c43f60c57dc0e15fa61eef06231d1`, after the updates above. Two
vulnerabilities remain, both assessed earlier:

- [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html),
  `rsa 0.10.0-rc.18`: 0.10.0 is patched, but russh pins the release candidate. The reachable private RSA
  authentication path is disabled and tested; public server-key verification remains.
  Cleared after 0.5.0 (12 December 2026): russh 0.65.4 brings `rsa 0.10.0`. Private RSA authentication stays disabled.
- [RUSTSEC-2026-0293](https://rustsec.org/advisories/RUSTSEC-2026-0293.html),
  `ringbuf 0.4.8` (fixed in 0.5, not yet adopted by librqbit): reachable through the torrent helper's librqbit stack as a
  byte ring buffer (`SharedRb<Heap<u8>>`); the panic-in-element-destructor
  prerequisite does not apply to `u8`. Specific to that usage, not an upstream fix.
  Still open on 12 December 2026: librqbit 9.1.0 keeps `librqbit-utp ^0.7`, whose latest release (0.7.0) needs `ringbuf ^0.4.7`.
- Cleared after 0.5.0 (12 December 2026, `Cargo.lock` only; cargo-audit then lists only `ringbuf` as a vulnerability):
  - `serde_json 1.0.157`: RUSTSEC-2026-0649 and 0650 need the `raw_value` feature. Only Tauri enables it, so it is in the desktop
    binary but not in `fetchpath.exe` (the engine that parses website JSON) or the torrent helper, which are built separately.
    A `--workspace` build unifies features and does enable it everywhere. 0659 needs a map with `bool` keys; Fetchpath has none.
  - `p521 0.14.1` (with `ecdsa 0.17.1`): RUSTSEC-2026-0662 needs signing of a prehash of 66 bytes or more. russh signs through
    `Signer::try_sign`, which hashes with SHA-512 (64 bytes), so keys used by Fetchpath need no rotation for this.
  - `curve25519-dalek 5.1.0`: RUSTSEC-2026-0620 needs a build with the AVX-512 backend, which no Fetchpath build enables.
- `glib 0.18.5` unsoundness and `proc-macro-error` maintenance warnings are
  outside the Windows target. `chrono` is reported unmaintained (no fix).
  No other warning remained at 0.5.0. On 13 December 2026 only `ringbuf` and `chrono` remain: Tauri 2.13 dropped
  `glib 0.18.5` and `proc-macro-error`.

GitHub secret scanning, push protection, dependency alerts and pinned Actions remain active. These checks complement review and tests; they do not claim that the software has no vulnerabilities.

## Acceptance and limits

A04 (no sudden power-loss test, `FP-077` waived 24 October 2026) is an accepted limit, not a demonstrated proof. No Internet speed advantage is claimed.

Windows 11 x64 only (except Linux-portable `fetchpath-relay`); no ARM64, remote hub, LAN access or remote control. Going back to `0.4.x` after SQLite queue migration is not supported. Torrents have no pause, per-file selection or seeding after completion. Claude Code's model-driven current download test remains owner-deferred. SmartScreen warnings and Smart App Control blocking remain consequences of the unsigned distribution; the Sandbox harnesses adjust SAC only in their disposable guest.
