# 0.5.0 release readiness (FP-159)

Assessed 28 November 2026 at `951a061` (FP-157 CLI and FP-158 desktop on top of FP-156), with the FP-160 Hub fixes at `f2f4cea`. **Published 29 November 2026** as `v0.5.0` from merge commit `e462cd1` after the owner checked the Engine 2.0 window and agent registration on this PC and accepted an unsigned build (no code-signing certificate exists). Installer `Fetchpath_0.5.0_x64-setup.exe`, SHA-256 `b30f1315b0c062563984ebfad7c2b77e0c74cf1d6095fa7e942ed743e54e97fd` (unsigned; the hash checks bytes, not the publisher); the downloaded asset matched `SHA256SUMS.txt`, and the same file is installed on this PC. Live Hub Xet is deferred to `FP-161`. The Sandbox clean install and `cargo audit` passed after the dependency updates below; CI passed at `72b8684`.

**Local candidate (FP-162).** Versions bumped to 0.5.0 and the full local gate passed: fmt, strict workspace clippy, `cargo test --workspace --locked --no-fail-fast` without `fetchpath-session` (685 passed, 0 failed, 8 ignored), `fetchpath-session` serially (all passed), `node tools/tests.mjs` (114 passed) and the notices check (regenerated: the M20 dependencies such as h3, SQLite and brotli had never been added). The `a_resume_of_a_large_remainder_uses_ranges` fixture now paces its server like its sibling test, because an unpaced loopback remainder could finish on one lane before the controller widened. `pnpm release` built the unsigned `Fetchpath_0.5.0_x64-setup.exe` (13.65 MiB), local build SHA-256 `d5e7ddd7671a07db05d28bdc301f6479240b28309a58cbd00ea3a2e5f7b8cfec`; this hash identifies the local bytes only and is not a release asset. Installed silently over the owner's 0.4.1 on this PC after copying `%APPDATA%\app.fetchpath.desktop` to `app.fetchpath.desktop.backup-0.4.1-20261128` (verified identical): the CLI reports 0.5.0, installed binaries match the build (the desktop differs only in Tauri's 3-byte bundle-type marker), the 11-job JSON queue migrated to `queue-v1.sqlite3` with `*.pre-sqlite` copies and the downgrade stub, and the desktop opened and connected to the engine. No download was run through the installed copy, to keep the owner's queue clean.

**Security update and rebuild.** `cargo audit` (cargo-audit 0.23.0, RustSec database `3eebb903`) found 16 vulnerabilities. Semver-compatible lockfile updates cleared 14: cookie 0.18.3, crypto-bigint 0.7.11, ctutils 0.4.8, libz-sys 1.1.33, quinn-proto 0.11.19, quinn-udp 0.5.16, rmcp 3.9.0 (the lowest fixed version; 3.12 would add five crates), rustls-webpki 0.103.17, url 2.5.9, webpki-root-certs 1.0.12 and rustix 1.1.6; no crate was added. After the update: strict workspace clippy passed, `cargo test --workspace --locked --no-fail-fast` without `fetchpath-session` 685 passed, 0 failed, 8 ignored, `fetchpath-session` serially passed, and the notices were regenerated. The rebuilt unsigned installer (13.69 MiB) has local SHA-256 `73a19dfe6b79c762a479afee23fdaf1d057772759bc3af741e2cbc810b0f4703`, identifying the local bytes only. `sandbox-lifecycle.ps1` passed with it in Windows Sandbox (guest 10.0.26100): default Full install, CLI download, `/UPDATE /COMPONENTS=cli` keeping Full, desktop download matching the CLI bytes, and uninstall removing the folder, PATH entry and native host keys while keeping data ([evidence](evidence/windows/sandbox-lifecycle.json)). The first run on the earlier build failed in the harness: `Open-Popup` acted on the Add button before the first-launch window was ready; it now retries with the window in front, as `Invoke-Control` does.

**Evidence that holds (details in [ENGINE-REDESIGN.md](ENGINE-REDESIGN.md)).** Post-WAL loopback pairs verified (engine overhead +59 ms `unshaped`, +83 ms `no-etag`). Live HTTP/3 negotiated to two public hosts with fallbacks to h2 and HTTP/1.1 on others; live bad-certificate refusals. Live FTP, FTPS and SFTP outputs verified, with host-key and CA refusals. Controlled H3, blocked-UDP and FTP-family fixtures passed. `fetchpath-session` tests (legacy JSON to SQLite migration, read-only future versions, rollback) passed, and the process-kill resume passed on SQLite.

**Unresolved gates.**

1. **Hub Xet is not supported live (A07, deferred to `FP-161` by owner decision).** FP-160 fixed two causes: the revision listing omits `xetHash` (now read from the pinned `/tree` listing) and `fetch_single_request` dropped the CAS Bearer token. The remaining cause is a format gap: the FP-155 parser expects per-chunk SHA-256 digests that the live CAS reconstruction never sends (it serves binary, usually LZ4-compressed xorbs with keyed BLAKE3 chunk hashes). Live pinned Hub jobs therefore complete as `pinned_http`, which is safe (SHA-256 verified, correct bytes). 0.5.0 may ship with Xet documented as not yet live; no Xet speed or reuse claim against the Hub is made.
2. **Package checks beyond this PC.** Version bump, NSIS build, upgrade over 0.4.1 with queue migration, and desktop and CLI launch passed locally (FP-162). The Sandbox clean install and uninstall keeping data passed. Agent registration is being checked by the owner on this PC; a signed build is pending. The other Sandbox harnesses (agent installer, sign-in, packaging upgrade) were not run for 0.5.0.
3. **Queue migration on the packaged build.** Covered by unit tests and a scratch-engine kill and resume only. A downgrade from 0.5.0 to 0.4.x after migration is guarded by the migration stub but not exercised on an installed upgrade; the owner waived that check for 0.5.0 (28 November 2026).
4. **Live blocked-UDP fallback** was not forced on the real network (firewall change not made); controlled fixture only. `speed.cloudflare.com` fell back with `http3_udp_blocked_fallback` while UDP worked to other hosts; cause unknown. Live H3 ran through `fetchpath-http-bench`, not an engine job.
5. **Not run for 0.5.0:** a desktop window and accessibility check on the new Engine 2.0 views, and CI at the candidate commit (the full workspace tests and strict clippy ran locally for FP-162). Power-loss durability stays an accepted limit (A04).
6. **Speed claims.** Loopback overhead did not improve as a ratio against FP-148 (x1.26 and x1.33 against x1.16 and x1.37, noisy). No Internet speed advantage is claimed; the live Hub pair compares Fetchpath pinned HTTP (3.16 s cold) with `hf_xet` (3.49 s) on one 17.7 MB file only.

**CI fix after the build.** CI on PR #78 found that an FTP or SFTP download paused after its last byte but before completion kept only the last periodic checkpoint, so Resume could start again from byte 0 (the SHA-256 still matched; nothing mixed). The compatibility transfer now commits every written byte on that pause; an independent strong review approved it. A pause that arrives while the final hash is joining can still fall back to the last periodic checkpoint (at most about 1 s of transfer). The 73a19dfe installer predates this fix, so the release build must come from the final commit.

**Retry fix after the reinstall.** Checking the installed build found that a failed automatic retry kept its retry time (an FP-150 regression): the job read as "retrying" with a past time, no further retry ran, and `fetchpath add --wait` never returned. `reconcile_locked` now drops any retry time not still ahead on a scheduled record, whether or not automatic retry is on; a strong review and a repair recheck approved it.

**Installed check at `72b8684`.** CI passed on PR #78. The installer built from it (local SHA-256 `5553caccd1bd7fe8c6eaff787c64db3e007e981aba92fd24f3a569811c10fea4`, local bytes only) installed silently over the candidate on this PC. Through the installed CLI: `add --wait` to a refusing FTP server ended with the error after the three automatic attempts (106 s); a job left "retrying" by the earlier build was retried and then read as failed; a 1 GiB HTTPS download paused at 7 % and resumed from there (18 % 15 s later); `--at +2m` scheduled; `list`, `show` and `cancel` worked. The OVH and Cloudflare speed hosts answered 429 and 403 during the pass, so Hetzner was used. With C: below the automatic reserve (5 % of 476 GB) every job correctly waited for space until build output was cleaned.

**Known limit, unchanged since 0.4.x.** Cancel keeps the hidden-named staging pair (`.fetchpath-*.part` and its checkpoint) beside the destination, because session jobs are created recoverable so a retry of the same link and path resumes. The files are not marked hidden. The manual checklist line "no partial file is left" therefore fails; changing it is an engine behaviour change for a later release.

**Next actions.** Signing waits for a certificate: set `FETCHPATH_SIGN_THUMBPRINT` for a later release (docs/development/WINDOWS-PACKAGING.md).

# 0.4.1 security patch (FP-114)

**Published 25 October 2026** as `v0.4.1` after the owner authorized it, built
from merge commit `79a1658`. Installer `Fetchpath_0.4.1_x64-setup.exe`,
SHA-256 `83408017ca47d183330750f6b8bcf26a6211c3c831716003ba0ff92ef6a1726b`
(unsigned; the hash checks bytes, not the publisher). An earlier build of the
same tree hashed differently, so only this one is the asset.

It carries russh 0.64.1 (two upstream fixes), vite 8.3.4 (dev server only; the
installed app does not ship it) and routine tokio, hyper-util, uuid and
toml_edit updates. No product, data or protocol change.

Evidence: fmt, strict clippy, `cargo test --workspace --locked` (710 passed, 0
failed, 9 ignored), `node tools/tests.mjs` (99 passed), backlog and notices
checks; GitHub CI passed on PR #39. Installed over 0.4.0 on this PC: the CLI
reports 0.4.1 and the installed binary matches the build. Not run: the Sandbox
clean-install and upgrade harnesses, a desktop window check, `cargo audit`. The
SFTP path has no live-server test. `sha2` 0.11 (does not compile without changes
to the checksum code) and Tauri 2.12 (needs Rust and npm updated together) are
deferred as Dependabot PRs #27, #28, #30 and #36. The 0.4.0 record follows.

# 0.4.0 release gate

FP-113, recorded 19 October 2026 on Windows 11 x64. This replaces the 0.3.0
gate, kept in Git at tag `v0.3.0` with its evidence.

## Verdict

**Published 20 October 2026** as `v0.4.0` after the owner authorized it. PR #32
was merged (`bb1e325`) and the installer rebuilt from that commit. The installer
is unsigned; its hash checks bytes, not publisher authenticity.

Built installer `Fetchpath_0.4.0_x64-setup.exe`, SHA-256
`434468124ccbd4b24778264af2763e728116c91bd719e7bde1e3698244deb487`
(rebuilt from `bb1e325`, the published asset; the earlier candidate build
hashed differently).

0.4.0 is a minor release: it adds in-app agent connection, the headless
installer and a "no limit" disk reserve. 0.3.0 can still open a 0.4.0 queue.

## Current evidence

| Check | Result |
| --- | --- |
| Workspace | `cargo test --workspace --locked --no-fail-fast`: 710 passed, 0 failed, 9 ignored. |
| Static checks | Workspace strict clippy (`-D warnings`) and `cargo fmt --check` passed. |
| Repository | `node tools/tests.mjs` (with the debug host built): 99 passed. `node tools/tasks.mjs check` passed. Extension tests: 13 passed. |
| Desktop and web | `tsc`, `pnpm build` and `pnpm build:web` passed. `pnpm audit --prod`: no known vulnerabilities. |
| Reviews | Independent strong review of the new start-time folder-grant check (FP-112): four findings, all repaired, repair recheck passed. Independent strong review of `tools/install/install.ps1` (FP-109, never reviewed before): eight findings, repaired; the script parses and rejects bad arguments. |
| CI | GitHub `checks` passed on PR #32 at commit 6660571 (14 min; an earlier duplicate run was cancelled by the newer one). |
| Package | Release build passed (after two attempts were stopped by low memory). Installed over the previous build with `install.ps1 -SetupFile` and the hash above: the CLI, extension and desktop report 0.4.0, the desktop started, and agent registrations were not touched. |
| Web UI | With the web UI on, the live listener sends `no-store`, `no-referrer`, `nosniff` and the CSP with `base-uri`, `object-src` and `form-action`; it was turned off again. A signed-in page load was not observed. |
| Accessibility | `ui-accessibility.ps1` against the installed 0.4.0 desktop (tightened CSP): passed, no failures. |
| Real PC | An earlier build of this tree (before the folder-grant check and the popup change) was installed, upgraded over 0.3.0 and run: headless install, upgrade, agent host connect and removal, uninstall keeping data. See LOCAL-QUALITY.md. |

## Not run

- A clean install and a public 0.3.0-to-0.4.0 upgrade through the Sandbox harnesses (this PC's upgrade was from an earlier build of the same line).
- A signed-in web UI page in a browser with the new CSP (the sign-in link opens only the default browser).
- A real-browser popup send; the reported first-click failure was never reproduced, so the popup change addresses its likeliest causes only.
- `cargo audit` and secret scanning (tools not installed on the build PC).
- FP-077 power-loss was waived on 24 October 2026. The cut will not be run. `tests/compatibility/windows/power-loss.ps1` remains the harness. A04 is an accepted limit, not a demonstrated proof. Windows Sandbox stop is not a power-loss test.

## Dependency advisories

Re-run for 0.5.0 with cargo-audit 0.23.0, RustSec database revision
`3eebb903ba6c43f60c57dc0e15fa61eef06231d1`, after the updates above. Two
vulnerabilities remain, both assessed earlier:

- [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html),
  `rsa 0.10.0-rc.18`: 0.10.0 is patched, but russh pins the release candidate. The reachable private RSA
  authentication path is disabled and tested; public server-key verification remains.
- [RUSTSEC-2026-0293](https://rustsec.org/advisories/RUSTSEC-2026-0293.html),
  `ringbuf 0.4.8` (fixed in 0.5, not yet adopted by librqbit): reachable through the torrent helper's librqbit stack as a
  byte ring buffer (`SharedRb<Heap<u8>>`); the panic-in-element-destructor
  prerequisite does not apply to `u8`. Specific to that usage, not an upstream fix.
- `glib 0.18.5` unsoundness and `proc-macro-error` maintenance warnings are
  outside the Windows target. `chrono` is reported unmaintained (no fix).
  No other warning remains.

The new web UI dependencies (hyper, hyper-util, http-body-util,
tokio-tungstenite) have no advisories. GitHub secret scanning, push
protection, dependency alerts and pinned Actions remain as for 0.2.0. These
checks complement review and tests; they do not claim that the software has
no vulnerabilities.

## Acceptance and limits

A01, A09 and A13 for the web UI rest on FP-104's tests, G10 and review. The
0.2.0 acceptance evidence still applies to the unchanged engine. A04 (no
sudden power-loss test) is an accepted limit, not a demonstrated proof. A06
(no HTTP/3) remains partial. No Internet speed advantage is claimed.

Windows 11 x64 only; no ARM64, remote hub, LAN access or remote control. The
web UI's awaiting-approval view was not exercised in a browser. Going back to
0.2.0 after adding downloads from a browser is not supported. Torrents have
no pause, per-file selection or seeding after completion. Claude Code's
model-driven current download test remains owner-deferred. SmartScreen
warnings and Smart App Control blocking remain consequences of the unsigned
distribution; the Sandbox harnesses adjust SAC only in their disposable guest.
