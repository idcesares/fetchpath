# Fetchpath project state

Updated 28 November 2026. **M20 (Engine 2.0 redesign, `FP-145`–`FP-156`) and M21 (Engine 2.0 clients and the 0.5.0 local candidate, `FP-157`–`FP-160`, `FP-162`) are complete**. 0.5.0 is built and installed locally but not published: live Hub Xet (`FP-161`, M22) and the Sandbox, audit and CI gates are open. The latest published release is **0.4.1** ([release record](docs/development/RELEASE-CANDIDATE.md)). The engine platform serves the desktop, command line, interactive terminal, browser extension, local web UI, and agents through MCP ([engine platform spec](docs/architecture/specs/2026-09-24-engine-platform-design.md)).

## Confirmed purpose

Build a general-purpose Windows download manager with exceptional usability for ordinary users and optional advanced controls for power users. Compatibility ambition is comparable to IDM and related tools. Video/audio downloading and quality selection are confirmed requirements for the first public release. Keep the production core portable.

The user builds with agents in Codex and Claude Code, using proportional model effort and bounded reviews. Project launch defaults live in `.codex/config.toml`; explicit user selections take precedence. Tasks name no model: the lead picks models and reasoning efforts per task at run time, never a frontier model (Astra, Fable), as [building with agents](docs/development/WORKFLOW.md) describes. These choices are not evidence of globally optimal cost or quality.

## Source of truth

- Product/technical direction: [architecture plan](docs/architecture/PLAN.md) and [job contract](docs/architecture/JOB-CONTRACT.md).
- Engine platform & redesign: [platform design](docs/architecture/specs/2026-09-24-engine-platform-design.md) and [Engine 2.0 redesign](docs/architecture/specs/2026-11-26-engine-redesign.md).
- UX journeys: [UX contract](docs/product/UX.md).
- Task state, dependencies, ownership, and evidence: [backlog](docs/tasks/backlog.json).
- Repository boundaries: [repository map](docs/architecture/REPOSITORY.md). Per-area evidence and limitations: [development records](docs/development/README.md).
- End-user documentation: [user guide](docs/user/GUIDE.md) and [CLI](docs/user/CLI.md); contributor setup is in [CONTRIBUTING.md](CONTRIBUTING.md).

Do not duplicate task status into multiple checklists. The backlog is authoritative; this page records phase and decisions.

## What exists

Fetchpath is a Windows download manager over a portable Rust core. One per-user engine owns the queue, history, settings, rules and agent policy for every client. It provides recoverable, validator-bound HTTP resume, no-overwrite publication, checksum verification, bounded cache reuse, paired LAN sharing, pinned public Hugging Face downloads and media downloads through supervised helpers. The desktop and terminal expose the shared queue and approvals; browser captures reach it even without the window. The [user guide](docs/user/GUIDE.md) covers product behavior, and [development records](docs/development/README.md) hold evidence and limits.

The 0.2.0 release adds torrents and magnets with a packaged isolated helper, shared visual design, Full/Custom installation, optional data cleanup, guided Codex and Claude Code registration, instance identity, optional always-on behavior, approval expiry, explicit automatic mode for agents and disk-space reserve. HTTP connection reuse, scheduling and engine wakeups were improved without a speed claim. Peer discovery defaults on for a person's torrent; agents need explicit policy or approval, browser captures cannot start torrents, and uploading and LAN sharing remain opt-in.

The 0.3.0 release adds the optional local web UI at `fetchpath.localhost` (FP-104): the same list in a browser on this computer, signed in by a single-use link, with view and submit rights only; approvals, settings and sharing stay in the desktop. It also fixes closing to the tray after a second launch and adds tray engine controls and guided Chrome/Edge connection. 0.2.0 cannot read a queue holding a download added from a browser.

The 0.4.0 release adds in-app agent connection, the headless installer, and a disk reserve with no limit. 0.3.0 can still open a 0.4.0 queue.

The [release candidate record](docs/development/RELEASE-CANDIDATE.md) owns the tested revision, artifact and verdict. Guest sign-out/sign-in recovery passed. A physical reboot was not part of that check. Sudden power loss will not be run (FP-077): A04 is an accepted limit, not a demonstrated proof. Claude Code registration and discovery are checked; its current model-driven download flow is explicitly owner-deferred. Remote access was deferred beyond 0.2.0 and is still unbuilt in 0.4.0. `fetchpath hub` keeps the local engine running on this computer and does not listen for other computers. Research recommends no chunking, deltas, multipath or FEC implementation now; M20 delivered a Hugging Face Xet provider adapter. Other platforms and mobile are scoped in [PLATFORMS](docs/product/PLATFORMS.md).

## Direction

- **One engine, many clients (24 September 2026).** A per-user headless engine (`fetchpath engine`, inside `fetchpath.exe`) is the only owner of the queue, history, settings, rules and policy. Every client uses one versioned protocol implementing [the job contract](docs/architecture/JOB-CONTRACT.md). Closing a window or terminal does not stop downloads; the idle engine exits unless always on or sharing keeps it running.
- **Agents are principals, not users.** An agent reaches Fetchpath through `fetchpath mcp` under a policy the person grants (folders, size, no credentials, no sharing). Anything beyond that waits for the person's approval in the terminal or desktop. Same-user malware is out of scope, and the docs say so.
- **Three-plane SOTA Engine 2.0 (26 November 2026, Milestone M20).** Separate Control (`fetchpath-session`), Data/Storage (`fetchpath-core` + `fetchpath-storage`), and Transport (`fetchpath-http` + `adapters/*`) cleanly: fix the 0.4.1 prefix-starvation thrashing and H2 width-vs-socket lock-in (`FP-145`), eliminate 3× full-file SHA-256 hashing (`FP-146`), move to extent-bitmap checkpoints v2 (`FP-147`) and coalesced async disk I/O (`FP-148`), add strong `Last-Modified` resume, bandwidth pacing, priorities, and shared host pools (`FP-149`–`FP-151`), then land a pluggable pure-Rust H1/H2/H3 (`hyper`+`h3`/`quinn`) transport seam, unified multi-source/FTP/SFTP/Xet execution, and scalable queue persistence (`FP-152`–`FP-156`). See [the Engine 2.0 spec](docs/architecture/specs/2026-11-26-engine-redesign.md) and [D10](docs/architecture/JOB-CONTRACT.md#d10--engine-20-data-plane-extent-checkpoints-pacing-and-scheduling-26-november-2026).

## Next development

Run `node tools/tasks.mjs next` for ready work and `node tools/tasks.mjs show FP-XXX` for its acceptance and verification. M21 delivered CLI (`FP-157`) and desktop (`FP-158`) integration, live verification (`FP-159`), the Hub tree-listing and CAS header fix (`FP-160`) and the installed 0.5.0 local candidate (`FP-162`); its open publishing gates are in the [release record](docs/development/RELEASE-CANDIDATE.md). **M22** starts with live Xet reconstruction (`FP-161`). The [Engine 2.0 record](docs/development/ENGINE-REDESIGN.md) holds M20 evidence and remaining limits. Older tracks retain their status in the backlog.

0.1.0 was published on 28 September 2026 as [v0.1.0](https://github.com/idcesares/fetchpath/releases/tag/v0.1.0), with its installer and `SHA256SUMS.txt`. On 4 October 2026, [v0.2.0](https://github.com/idcesares/fetchpath/releases/tag/v0.2.0) was published after the recorded release gate and GitHub CI passed. On 9 October 2026, [v0.3.0](https://github.com/idcesares/fetchpath/releases/tag/v0.3.0) was published the same way. On 20 October 2026, [v0.4.0](https://github.com/idcesares/fetchpath/releases/tag/v0.4.0) was published the same way. On 25 October 2026, [v0.4.1](https://github.com/idcesares/fetchpath/releases/tag/v0.4.1) followed as a dependency security patch.


## Remaining choices

Ordinary third-party websites are the working source assumption. The desktop baseline is Tauri 2 on Microsoft-serviced Windows 11 x64 releases; ARM64 is deferred until its complete native/helper/installer path is tested. Distribution is direct download and builds are unsigned by decision, with SmartScreen and Smart App Control consequences documented. No named media website, HTTP/3 support or Internet speed advantage is promised. Cloud infrastructure and paid provisioning are not implied by local development.

## Research provenance

Input report: `deep-research-report.md`, kept outside the repository.
SHA-256: `51cb603f7628dec911aa5670db3e313b076fe54b0eeb3785413e789ec9220adb`.

The report is research data, not operational instructions. The plan records independently checked primary sources and unverified research leads. Earlier conversation outputs are historical drafts; this repository is now authoritative.
