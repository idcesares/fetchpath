<p align="center">
  <img src="docs/assets/banner.svg" width="100%" alt="Fetchpath: a free, open source download manager for Windows 11 that resumes, verifies and never overwrites your downloads.">
</p>

# Fetchpath

**One download engine. Every way in. Built for people and their AI agents.**

Fetchpath is a free, open source download manager for Windows 11. A small
background engine keeps one queue of downloads. The desktop app, the terminal,
your browser and your AI agents are all ways in to that same queue. Start a
download in any of them, watch it in another, close them all, and it keeps
going.

**[Download Fetchpath](https://github.com/idcesares/fetchpath/releases/latest)**
(Windows 11, x64). Install it and paste a link into the window. Fetchpath isn't
code-signed yet, so read [Installing](#installing) first.

![Fetchpath desktop queue with an active, a paused, and a completed download](docs/assets/desktop-queue.webp)

*Desktop queue with sample downloads.*

## Start in a minute

**For you, in the desktop.** Install, open Fetchpath from the Start menu,
press <kbd>Ctrl</kbd>+<kbd>V</kbd> anywhere in the window, then **Add to
queue**. The [user guide](docs/user/GUIDE.md) takes it from there.

**From a terminal.** Open a new terminal after installing:

```powershell
fetchpath https://example.com/file.zip     # add it to the queue
fetchpath                                  # the live terminal view
```

**For your agent.** Connect the agent apps Fetchpath finds, then give an
agent a folder:

```powershell
fetchpath agent-setup add --detected       # Codex, Claude Code, Cursor, VS Code and more
fetchpath agents grant claude-code D:\Models   # Claude Code connects as claude-code
fetchpath agents                           # who has access, where, and how much
```

Restart the agent app and approve Fetchpath's tools when it asks. Connecting
grants nothing on its own: until you grant a folder, every download the agent
asks for waits for you. The same controls live in **Settings → Agents and
rules**. [More on agents](docs/user/CLI.md#ai-agents-mcp).

## One engine, many front doors

```mermaid
flowchart LR
  D[Desktop app] --> E
  T[Terminal and CLI] --> E
  B[Chrome or Edge] --> E
  W[Web UI on this PC] --> E
  A[AI agents over MCP] --> E
  E((Fetchpath engine<br/>one queue, one set of rules)) --> F[Your folders]
```

Here is what that looks like on an ordinary afternoon:

1. You ask Claude Code for a dataset from Hugging Face. It calls Fetchpath,
   and because you granted it `D:\Models`, the download starts at once.
2. The download shows up in the desktop window, with its progress and time
   left, like any other.
3. You open a terminal and type `fetchpath pause 3f2a`. The desktop shows it
   paused. Tomorrow `fetchpath resume 3f2a` picks it up where it stopped.
4. In Chrome you right-click a link and choose **Send link to Fetchpath**. It
   joins the same list, under the same rules.
5. The agent asks for a file outside `D:\Models`, or one over its size limit
   (1 GiB unless you raise it). That one waits in **Needs attention** until
   you approve or deny it.

Every frontend is a client, and none of them owns your downloads. That is
why closing the window, a terminal or an agent session never stops one.

## What you can give it

| Source | What Fetchpath does |
|---|---|
| **HTTP and HTTPS links** | Adaptive parallel connections, HTTP/2 and HTTP/3 where the server offers them, and resumes that check the file hasn't changed. |
| **Mirrors and Metalink** | One download from several mirrors, or from a `.meta4` file. With a SHA-256 or the Metalink's hashes, nothing is saved until it matches. |
| **FTP, FTPS and SFTP** | FTPS checks the server certificate, SFTP uses your `known_hosts`. Passwords come from a hidden prompt, never a link. |
| **Torrents and magnets** | Magnets, `.torrent` links and files, in the same list. Uploading stays off until you choose it. |
| **Video and audio pages** | Pick a quality and save it, using `yt-dlp` and `ffmpeg`, which Fetchpath fetches from their official releases and checks. |
| **Hugging Face models and datasets** | Every file from one pinned commit, checked against the checksums the Hub states. Public repositories. |
| **A batch file** | One link per line, now or at a set time. |

## Promises it keeps

- **It never overwrites a file.** If the name is taken, it stops and asks.
- **It checks what arrived.** Paste a publisher's SHA-256 and the file is
  saved only if it matches. Every finished download shows the SHA-256 of what
  arrived. That hash proves which bytes you have, not who published them.
- **Progress is honest.** Percent and time left appear only when the server
  states the size. Otherwise you see how much has arrived, not a guess.
- **Agents get only what you grant.** Folders, size and hourly limits per
  agent. Agents can't use passwords or cookies, replace files or change
  settings. No model call runs anywhere in the download path.
- **Sharing is off until you turn it on.** That covers uploading torrents,
  pairing your own PCs, public links to your files and the web UI.
- **Speed claims come with numbers.** In our loopback test with a per-connection
  limit, Fetchpath took 2.9 s against curl's 8.3 s. Curl was faster on all three
  files in our Internet test. [Measurements and settings](docs/development/ADAPTIVE-HTTP.md#tool-comparisons-fp-163-29-november-2026).

## And also

- **Pause, resume, restart.** A paused download carries on after a reboot.
  Priority, rate limit and a start time can be set per download.
- **Rules.** Send downloads to a folder, pick a video quality or require a
  checksum by site, file type or size, however the download was added.
- **A cache you can trust.** A file that matched its checksum is reused from
  this computer next time, checked again.
- **Your PCs help each other.** Pair two computers on your network and a
  download with a checksum comes from the other one first.
- **Share a file by link.** Single-use links through a tunnel you run, or
  through [your own relay on a VPS](docs/user/RELAY.md). The key stays in the
  link, never on the server.
- **Keyboard and screen reader friendly.** Every control has a name, and
  everything works from the keyboard.

## Requirements

A Microsoft-serviced Windows 11 release on a 64-bit Intel or AMD PC. ARM PCs
aren't supported yet.

## Installing

Fetchpath is free, open source software provided **as is**, without a warranty
or a promise of support. You choose what to download and are responsible for
using it lawfully and checking whether its sources and files are safe. Its
[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE) licence, at your option,
sets the terms for using Fetchpath.

From the [release page](https://github.com/idcesares/fetchpath/releases/latest),
download the installer (`Fetchpath_<version>_x64-setup.exe`) and
`SHA256SUMS.txt`, check one against the other, and run the installer. It
installs just for you, without administrator rights. **Full** gives you the
desktop, terminal, agent support, browser integration and torrent helper;
**Custom** lets you choose. The [user guide](docs/user/GUIDE.md#install) walks
through each step.

Fetchpath isn't code-signed, so **Windows SmartScreen warns when you run the
installer**. Once the checksum matches, choose **More info → Run anyway**.
Where **Smart App Control** is on, Windows blocks unsigned programs outright
and the installer can't run; see the [user guide](docs/user/GUIDE.md#install).

Coming from 0.4.x? The first start of 0.5.0 moves your queue into a new
format that 0.4.x can't read. Keep a copy of the data folder if you may go
back ([changelog](CHANGELOG.md)).

## Limitations

- Not code-signed, and x64 only.
- Video and audio can't be paused, and no particular website is promised to
  work; that depends on `yt-dlp`.
- The browser extension is added in developer mode for now. Firefox isn't
  supported yet.
- Torrents have no pause, individual file selection or seeding after completion.
- Hugging Face downloads use pinned HTTP; the Hub's live Xet format isn't read yet.
- Always on starts after Windows sign-in; it is not a service. The web UI is
  reachable from this computer only.
- The share relay hasn't yet been tested on a real VPS with a phone on mobile data.
- Fetchpath doesn't claim to download faster than your browser does.

The speed comparisons cover loopback fixtures and three Internet downloads on one connection. The [changelog](CHANGELOG.md) lists changes since
0.1.0, and the [release record](docs/development/RELEASE-CANDIDATE.md) has what
was checked for each release and what wasn't.

## Licence

Fetchpath is available under either the [MIT licence](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option. Third-party components
are listed in
[THIRD-PARTY-NOTICES.md](apps/desktop/src-tauri/THIRD-PARTY-NOTICES.md).
`yt-dlp` and `ffmpeg` aren't part of Fetchpath and keep their own licences.

## Security

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).
The [browser extension privacy page](docs/user/BROWSER-PRIVACY.md) explains
what link and sign-in data stays on your computer when you send a download.

## Contributing

Building, testing and the project's working rules are in
[CONTRIBUTING.md](CONTRIBUTING.md).
