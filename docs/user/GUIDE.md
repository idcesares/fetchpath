# Fetchpath user guide

Fetchpath is a download manager for Windows 11. It keeps a queue of your
downloads, pauses and resumes them, survives restarts, and checks that what
arrived is exactly what you asked for. It can also save video and audio,
torrents and Hugging Face models.

**How it fits together.** A small background engine keeps the queue. The
window, the `fetchpath` terminal command, your browser, the web UI and AI
agents are all ways in to that one queue, so a download added in one shows in
every other, under the same rules. Closing any of them doesn't stop a
download. You can live in the window and never touch the rest, or hand the
routine fetching to an agent and keep the approvals for yourself.

This guide describes the current release; the
[release page](https://github.com/idcesares/fetchpath/releases/latest) lists
every published version. You don't need to read it all: the first two
sections are enough to start. After that, use it as a reference.

- [Install](#install)
- [Your first download](#your-first-download)
- [The download list](#the-download-list)
- [Pause, resume and restarts](#pause-resume-and-restarts)
- [Several links at once](#several-links-at-once)
- [FTP, FTPS and SFTP](#ftp-ftps-and-sftp)
- [Starting later](#starting-later)
- [Checking a download against a checksum](#checking-a-download-against-a-checksum)
- [Models and datasets from Hugging Face](#models-and-datasets-from-hugging-face)
- [Torrents and magnets](#torrents-and-magnets)
- [Video and audio](#video-and-audio)
- [Sending links from your browser](#sending-links-from-your-browser)
- [Your downloads in a browser](#your-downloads-in-a-browser)
- [Settings](#settings)
- [Requests from AI agents](#requests-from-ai-agents)
- [Download speed](#download-speed)
- [The command line](#the-command-line)
- [Uninstalling](#uninstalling)
- [When something goes wrong](#when-something-goes-wrong)

## Install

**What you need:** a Microsoft-serviced Windows 11 release on a 64-bit Intel
or AMD PC. ARM PCs such as
Snapdragon laptops aren't supported in this version.

Fetchpath is free, open source software provided **as is**, without a warranty
or a promise of support. You choose what to download and are responsible for
using it lawfully and checking whether its sources and files are safe. The
[MIT](../../LICENSE-MIT) or [Apache 2.0](../../LICENSE-APACHE) licence, at your
option, sets the terms for using Fetchpath.

1. From the [Fetchpath release page](https://github.com/idcesares/fetchpath/releases/latest),
   download two files: the installer, `Fetchpath_<version>_x64-setup.exe`
   (for example `Fetchpath_0.5.1_x64-setup.exe`), and `SHA256SUMS.txt`.
2. *Recommended:* check the installer arrived intact. In File Explorer, open
   the folder you saved them to, click the address bar, type `powershell` and
   press <kbd>Enter</kbd>. Then run:

   ```powershell
   Get-FileHash .\Fetchpath_*_x64-setup.exe | Format-Table Hash, Path
   Get-Content .\SHA256SUMS.txt
   ```

   The first line printed must be the same as the long code at the start of
   the matching installer's line in `SHA256SUMS.txt`. This checks that your copy
   matches the release asset; it does not replace a publisher signature.
   If they differ, delete both files and download them again.
3. Double-click the installer and follow its steps.
   Choose **Full** (recommended: the app, the terminal command, AI agent
   support, browser integration and the torrent helper)
   or **Custom** to pick components, as described in
   [Choosing components](#choosing-components). On the same page, an unticked
   box offers to download the video and audio tools from their publishers now;
   it defaults to No, and you can do it later in Settings. If you installed
   browser integration, choose **Run Fetchpath and connect my browser** on
   the finish page to see the Chrome or Edge setup steps. Without the desktop
   app, Setup offers to open the extension folder instead. Silent setup skips
   both. You choose whether to load the extension in the browser.
   Fetchpath installs just for you, doesn't ask for administrator rights,
   and goes into `%LOCALAPPDATA%\Fetchpath`. If you install the desktop app
   and your PC doesn't have the Microsoft Edge WebView2 Runtime (almost every
   Windows 11 PC does), the installer downloads it from Microsoft.
4. Open Fetchpath from the Start menu. A short welcome banner appears the
   first time; choose **Got it** when you've read it. If you installed only
   the terminal, the Start menu entry is **Fetchpath Terminal**.

**Updating.** Run the new installer over the old one. Your download list,
history, settings and the components you chose are kept. If downloads are
running, the installer stops Fetchpath first; each download keeps what it has
received and carries on from there the next time Fetchpath starts.
Going from 0.4.x to 0.5.0 or later, the first start moves the queue into a format
0.4.x can't read; copy `%APPDATA%\app.fetchpath.desktop` first if you may
go back.

### Choosing components

The download is the same size whatever you choose; the choice decides which
files are copied and which entry points (shortcuts, the `fetchpath` command on
your PATH, browser registration) are created. Installing a component never
gives an AI agent access, turns on sharing or downloads the media tools
by itself.

| Component | What you get |
| --- | --- |
| **Core** (always) | The engine, the `fetchpath` program (command line, terminal app and AI agent server in one file), the guides and licences |
| **Desktop app** | The Fetchpath window, Start menu and desktop shortcuts. Needs Microsoft WebView2 |
| **Terminal** | The `fetchpath` command and the terminal app on your PATH. Without the desktop app, a **Fetchpath Terminal** Start menu entry |
| **AI agents (MCP)** | Lets agent hosts start `fetchpath mcp`; a separate setup page connects selected Codex and Claude Code hosts. Agents get no access until you grant it |
| **Browser integration** | The browser host, Chrome and Edge connection, and extension folder. Firefox is not supported in this version |
| **Torrent helper** | Needed for torrent and magnet downloads. Uploading stays off until you choose it |

You need the app or the terminal, so you can manage downloads and approve
requests. Choosing AI agents with neither adds the terminal. Without the torrent
helper, a torrent link fails with a message that says to run setup again and add
it. A browser capture without the app goes to the engine's inbox and shows in
the terminal and in `fetchpath ls`; a video page waits for the desktop's
quality-selection flow.

**Changing components later.** Run the setup file again (download it again if
you no longer have it). When it finds Fetchpath installed, choose **Change
components**, which is selected for you; **Repair** reinstalls the components
you already have. Components you deselect are removed; your download list,
history, settings, agent grants, media tools and downloaded files are not
touched. An AI agent host configured with the full path to `fetchpath.exe`
keeps working under the same grants after you deselect AI agents or Terminal;
revoke it with `fetchpath agents revoke`. One configured with the bare
`fetchpath` command stops starting once the PATH entry is gone.

**Headless installation.** For a remote PC or an agent, `tools/install/install.ps1`
downloads a release, checks it against `SHA256SUMS.txt`, and installs silently with no
desktop window by default (`-Components cli,mcp`), optionally connecting
`-AgentHosts codex,claude-code` and setting up `-MediaTools`. `tools/install/SKILL.md`
is the same steps as an agent skill. Connecting a host later needs no reinstall:
`fetchpath setup --agents` (or `fetchpath agent-setup add <HOST>`), or **Settings → Agents and rules**.
Run `fetchpath setup` (or check **Settings → Integrations → Setup checklist**) anytime to verify media tools, JS runtime, torrent helper, browser bridge, and AI agent status.

**Quiet installation.** These switches go after the setup file name:

| Switch | Effect |
| --- | --- |
| `/S` | Silent. A fresh PC gets Full; an existing install keeps its components. Never downloads media tools, never shows browser guidance |
| `/P` | Passive: progress shown, no questions |
| `/COMPONENTS=desktop,cli,mcp,browser,torrent` | Installs exactly those (Core is implied; any order). `/COMPONENTS=full` is Full. Ignored with `/UPDATE` |
| `/AGENTHOSTS=codex,claude-code` | Explicitly connects those hosts for your Windows user; requires AI agents (MCP). Omit it to create no new connections |
| `/NS` | No shortcuts |
| `/UPDATE` | The in-app updater's mode: keeps the stored components, removes nothing |
| `/R` | Starts the desktop app afterwards, if it is installed |
| `/D=FOLDER` | Install folder (last, no quotes) |

Setup exits with code **10** and changes nothing when the `/COMPONENTS` value
cannot be used: an unknown name (`web` is not in this build), an empty entry,
neither `desktop` nor `cli`, or `mcp` without one of them. Quiet setup does not
add the terminal for you. The reason is written to `%TEMP%\fetchpath-install.log`.
Exit code 1 is Cancel and 2 is setup's own failure. To install the video and
audio tools in a deployment, run `fetchpath tools install --yes` afterwards.
Agent connection or cleanup failures use exit code **11**. Setup has already
registered the browser connection and the `fetchpath` command by then; resolve the
reported configuration problem and retry while Fetchpath remains installed.

**"Windows protected your PC."** Fetchpath isn't signed with a
code-signing certificate, so Microsoft Defender SmartScreen doesn't recognise
it and warns when you run the installer. If you downloaded it from the
official release page and the checksum matched in step 2, choose
**More info**, then **Run anyway**. If you got the file anywhere else, don't
run it. The installer may also show the publisher as unknown, for the same
reason.

**"An App Control policy blocked this file."** This is Smart App Control, a
Windows 11 protection that is on for some new installations. It blocks
programs that are not signed, with no option to run them anyway, so the
unsigned installer cannot run while it is on. You can see its state in
Windows Security → App & browser control → Smart App Control. Turning it off
is your decision to make; Fetchpath does not ask you to, and a signed build is
the real fix.

**"Allow Fetchpath on your network?"** Windows Firewall may ask when you
pair computers or turn on LAN sharing, from the desktop or command line.
Sharing is off until you choose it.

## Your first download

1. Copy a link to the file you want, for example from your browser.
2. Click anywhere in the Fetchpath window and press <kbd>Ctrl</kbd>+<kbd>V</kbd>.
   The **Add download** window opens with the link already filled in.
   You can also choose **Add download** at the top of the window.
3. Fetchpath suggests a name in your Downloads folder. Keep it, type another,
   or choose **Choose…** to pick a place.
4. Choose **Add to queue**.

The download appears in the list with its progress, speed and time left. When
it finishes, choose **Open folder** to see it in File Explorer.

Fetchpath **never overwrites a file**. If a file with that name is already
there, the download stops and asks you to choose a new name.

## The download list

Each row shows the file name, where it came from, and its state. While a file
downloads, the row also shows its progress, speed and time left.

- **Percent and time left appear only when the website says how big the
  file is.** When it doesn't, Fetchpath shows how much has arrived so far
  rather than guessing.
- The **SHA-256** shown on a finished download is a fingerprint of the file
  Fetchpath computed on your computer. It proves which bytes you have. It
  doesn't prove who published them. For that, compare it with a checksum the
  publisher lists (see [below](#checking-a-download-against-a-checksum)).
- Use the filters (**Active**, **Paused**, **Completed**, **Needs attention**…)
  and the search box (<kbd>Ctrl</kbd>+<kbd>F</kbd>) to find downloads.
- **Remove** takes a finished download off the list. The file stays on your
  computer.

The number at the top of the window shows how many downloads are active right
now.

## Pause, resume and restarts

**Pause** stops a file download and keeps what has already arrived.
**Resume** carries on from that point, even after you restart Fetchpath or
your computer, as long as the website still offers the same file. If the file
has changed on the website, Fetchpath starts again rather than joining two
different versions together.

**Pause all** and **Resume all** appear when there's more than one download to
act on.

Video and audio downloads can't be paused. You can cancel them and start again.

Downloads run in the background, so closing the window never stops them.
By default the window goes to the notification area (near the clock); click
the Fetchpath icon there to bring it back. **Close desktop and tray (downloads continue)** in that icon's
menu ends the window and the icon, and downloads still finish. **Close desktop,
tray and engine (stops downloads)** also stops the engine, and **Stop engine
(stops downloads)** stops it but leaves the window open and asks first; the window shows the engine
as stopped until you start it again. Fetchpath's
background part stops by itself about a minute after the last download ends
and every window is closed, unless **Always on** or LAN sharing keeps it
running. To stop downloads, pause or cancel them first.

**Always on** in **Settings → General** keeps the engine running without a
window and starts it when you sign in to Windows. While downloading it asks
Windows to keep the computer awake; it does not wake a sleeping computer or
run before sign-in. Sign-out/sign-in recovery was verified in Windows
Sandbox. A physical reboot is untested. Sudden power loss will not be run,
and Fetchpath does not promise recovery across one.

If Fetchpath's background part was stopped on purpose, for example with
`fetchpath engine stop`, the window says so and offers **Start Fetchpath**;
downloads carry on from where they were once you start it.

## Several links at once

Paste several links, one per line, into **Add download**. A preview lists
every file and where it'll be saved. The first file uses the name you choose;
the others go in the same folder under their own names, and no two are given
the same name.

For several HTTP or HTTPS links to the **same file**, choose **Mirrors** from
**File source**, paste one link per line and choose where to save the file.
For a local Metalink, choose **Metalink file (.meta4)**, pick the file and
choose where to save the download.
Fetchpath uses the mirrors and checksums in the first file entry.

## FTP, FTPS and SFTP

In **Add download**, use **File or batch** and enter one server address.
Enter your user name and password in the sign-in fields. FTP and FTPS can
also use anonymous sign-in. FTP sends credentials without encryption.
FTPS checks the server certificate. If your server uses a private certificate
authority, choose its PEM CA bundle.

For SFTP, choose a password or an SSH private key and enter the key's
passphrase if it has one. Provide a trusted `known_hosts` file with the
server's host key. Fetchpath checks the host against that file. Windows
protects the saved sign-in details so the engine can use them when resuming.

## Starting later

Open **Advanced options** in **Add download** and set a **Start time**. The
download waits in the list as *Scheduled* and starts at that time, as long as
Fetchpath is running. If Fetchpath isn't running then, the download starts the
next time you open it. Fetchpath never wakes a sleeping computer.

**Start now** on a scheduled row starts it straight away.

## Checking a download against a checksum

Many publishers list a SHA-256 checksum next to their downloads. To have
Fetchpath check it:

1. In **Add download**, open **Advanced options**.
2. Paste the publisher's SHA-256 into **SHA-256 checksum**. Capital letters,
   spaces around it and a leading `sha256:` are all fine.
3. Add the download as usual.

If the file matches, the row says it **matches the checksum you entered**. If
it doesn't, Fetchpath **doesn't save it**. The row shows both checksums, with
**Edit checksum** and **Retry**. A mismatch usually means the checksum was
copied from the wrong line, or the file on the website has changed.

A match tells you the file is exactly the one that checksum describes. How far
to trust it depends on where you got the checksum.

This works for one file at a time, not for a batch.

Fetchpath keeps a copy of each file that matched its checksum. If you download
the same file again with the same checksum, it is copied from that copy and
checked again, without using the network, and the row says **Reused from this
computer's cache**. **Settings → Storage and sharing → Cache** shows how much it holds, sets its
size and clears it.

## Models and datasets from Hugging Face

Paste a Hugging Face link, such as `https://huggingface.co/owner/name`, into
**Add download**. Fetchpath looks the repository up and says which commit it
will download, how many files and how large, and how many it checks against
the checksum Hugging Face states. Choose the folder: the files go in a folder
named after the repository, with the repository's own layout. Every file
comes from the same commit, even if the repository changes while you
download. Only public repositories work for now.

## Torrents and magnets

Install the **Torrent helper** component, then paste a magnet link or an
HTTPS `.torrent` link into **Add download** and choose **Torrent** if needed.
You can also use a local `.torrent` file. Fetchpath puts the contents in a new
folder named after the torrent, under your default Downloads folder or the
folder chosen by a matching rule. If the name is taken, a number is added;
existing folders are never merged or overwritten. A full destination path
chooses the exact new folder instead.

Peer discovery is on for torrents you add yourself: other peers can see your
IP address. **Uploading** is off unless you explicitly turn it on for that
download. **Cancel** stops all peer activity. There is no pause, individual
file selection or seeding after completion.

Torrents appear in the same list as other downloads. Without the helper,
Fetchpath asks you to run setup again and add it. Browser captures cannot
start torrents. Agents need discovery approval unless you have explicitly
enabled automatic mode inside their granted folders; uploading still needs
approval. See [the torrent command](CLI.md#downloading) for terminal use.

## Video and audio

Fetchpath can save video and audio from pages that the free tool `yt-dlp`
supports, and lets you choose the quality. It needs two programs, `yt-dlp` and
`ffmpeg`, which don't come with Fetchpath (Fetchpath also detects copies already
on your `PATH`, and automatically passes a detected JavaScript runtime such as
Deno or Node.js 22+ to `yt-dlp` when a site needs player scripts).

**Set them up once:** choose the optional setup step in the installer, or open
**Settings → Integrations → Video and audio** and choose
**Download and set up**. Fetchpath downloads specific versions from their
publishers' official releases and installs them only if they match the
checksums recorded in this version of Fetchpath. It shows each program's
licence before you start. If you already have both programs, choose **I
already have them…** and pick the folder that contains them.

From a terminal, `fetchpath tools install` does the same after listing what
it will download and asking, and the interactive terminal offers it when you
paste a video link before the programs are set up.

**Then:**

1. Copy the video page's link and paste it into Fetchpath.
2. Fetchpath recognises it as video, checks the available qualities and picks
   the best one up to 1080p, named after the video. This takes a few seconds.
3. Choose another quality if you like. The list shows only formats `yt-dlp`
   confirmed, plus **Audio only**.
4. Choose **Add to queue**.

Fetchpath decides on its own whether a link is a file or a video. If it guesses
wrong, choose **File or batch** or **Video or audio** yourself; that choice
sticks for that link.

**Good to know:**

- Fetchpath doesn't promise that any particular website works. Websites
  change often, and whether a page can be saved depends on `yt-dlp`.
- Only save what you have the right to save. Respect the website's terms and
  the creator's rights.
- Fetchpath checks video pages without your browser login. If a page needs
  sign-in or human verification, open it in your browser. A site can play
  a video there and still refuse a separate download.
- If the site limits requests, wait before choosing **Inspect again**.
  Fetchpath leaves that retry to you. If YouTube requires a Proof of Origin
  (PO) token, the current tools cannot confirm that stream.
- For a player script error, check the yt-dlp and JavaScript runtime versions
  under **Settings → Integrations → Video and audio**. If a quality disappears
  or the link expires, inspect the current link and select an available quality.

## Sending links from your browser

The Fetchpath installer registers the local bridge for Chrome and Microsoft
Edge, and can open the extension folder with setup instructions. You add the
extension to your browser once:

The [browser extension privacy page](BROWSER-PRIVACY.md) explains what the
extension reads, sends to the local app, and keeps on your computer.

1. Open **Settings → Integrations → Browser extension** and choose
   **Install Chrome extension** or **Set up Edge**.
2. In the profile you want, choose **Extensions → Manage extensions** and
   turn on **Developer mode**. In Chrome, you can also enter `chrome://extensions`.
3. Drag the **browser-extension** folder selected in File Explorer onto that page.
   Leave the folder in its original location. If dragging fails, expand **Copy
   addresses or use Load unpacked** in Settings and follow the folder picker instructions.
4. Settings confirms the connection automatically. To recheck, click Fetchpath
   in the browser toolbar. The popup should say **Connected to Fetchpath**.

Desktop updates replace the files in the same folder while Browser integration
is installed. Click Fetchpath in the toolbar and choose **Reload extension**
when offered, or choose **Reload** on its card in **Manage extensions**.
A past confirmation in Settings shows
the last check for that browser on this PC, across profiles.

**Using it:**

- **Click the Fetchpath button** in the toolbar. It shows whether Fetchpath is
  connected, and **Send this page to Fetchpath** sends the page you're on,
  which is how you save a video from its page.
- **Right-click** a link and choose **Send link to Fetchpath**, an image and
  choose **Send image to Fetchpath**, a video and choose **Send this video to
  Fetchpath**, or an empty part of a page and choose **Send this page to
  Fetchpath**.
- Fetchpath opens (or comes to the front) with what you sent. A file starts
  downloading; a video page opens **Add download** with a quality chosen, so
  you only need to confirm.
- A file you send starts downloading even if the window can't open. A video
  page waits, however long, until you next open Fetchpath.

**Choosing photos and videos from a post**

1. Open the individual Instagram post or reel, Facebook publication, X post
   or TikTok post in its own page and click Fetchpath in the toolbar.
   **Copy post link** keeps the publication identifier and, when present,
   Instagram's slide number. It leaves out share tracking.
2. Check the loaded photos and videos you want and choose **Send selected**.
   To send one directly, choose **Pick on page** and click the image or video
   within 15 seconds. Escape cancels. Your ordinary clicks stay unchanged
   outside this mode. These two actions omit cookies by default. If a file
   needs sign-in, check **Use browser session** before the next send or pick.
   Only cookies allowed for the file address can be used. Check the queue
   before retrying a timeout and use the same setting for that retry.
3. The list includes up to 20 matching files. Item numbers follow page order.
   Slide numbers appear when the site supplies them. Advance a carousel and
   reopen the popup to load more. If the site hides the file or Fetchpath
   cannot match the post, try right-clicking the image itself.
4. For an Instagram video, move to the video slide first. Reopen the popup
   and choose **Review post in Fetchpath**. Keep the `img_index` in a copied
   link. Without it the video helper checks only the first slide. Photo slides
   are available through **Send selected**.
5. For a stream or YouTube video, choose **Review post in Fetchpath** or paste
   the publication link into **Add download**. Check the available video or
   audio qualities. **Use public preview image** asks for the page's advertised
   image, which can be a cover or thumbnail. A pasted link alone cannot show
   all the slides available in a signed-in tab.
6. To watch offline in YouTube, open the video on `www.youtube.com/watch`,
   check **Use browser session** and choose **Open YouTube download options**.
   If the video menu opens, choose **Download**. YouTube may require Premium.
   This stays in [YouTube's offline library](https://support.google.com/youtube/answer/11977233?hl=en).
   Fetchpath's video helper remains signed out.

For Instagram photos the extension checks the image signature before sending
the file. For example, a JPEG served at a `.png` address gets a `.jpg` name.
If the check fails, the original name is kept. Existing files are unchanged.

Site layouts and access rules change. Signed links can expire. If a transfer
fails, check the queue before sending again and reopen the post for a fresh link.

Right-click and automatic file sends include your browser's applicable cookies
by default. The cookies go to Fetchpath on this
computer and then only to the website they belong to. To block Fetchpath on a
website, open the toolbar popup there and turn off **Allow Fetchpath on** that
website. The extension does not run in private windows. (Video pages are handed over without your sign-in.) See
[extension privacy](BROWSER-PRIVACY.md).

**Automatic mode.** In the toolbar popup, turn on **Send downloads to Fetchpath
automatically** and allow the download and request permissions. Fetchpath
becomes the default for eligible HTTP and HTTPS file downloads in this profile.
Form submissions, private windows, unverified requests and files Chrome
finishes before they can be paused stay in the browser.

- Choose **Keep next download in browser** for a one-time exception. It expires
  after two minutes. Use **File types to keep in the browser** to save a list
  such as `pdf, zip, tar.gz`. Clear the list and save to remove the exceptions.
  You can also turn off **Allow Fetchpath on** for the current website.
- Chrome keeps the original paused while Fetchpath works, including retries.
  When Fetchpath succeeds, the extension clears that paused copy. If the host
  is unavailable before handoff, refuses the request or reports a final transfer
  failure, the extension tries to resume the original. The site must still
  allow the download to continue.
- Cancelling a job, a required review or a checksum failure does not start
  a browser retry. If contact is lost after submission, the extension waits
  for the result to avoid a duplicate. Reopen Fetchpath to restore contact.
  Manage active jobs in Fetchpath. If you resume or cancel the original in
  Chrome, the extension also asks Fetchpath to stop that transfer.

**Why "Developer mode"?** The extension isn't listed in the Chrome Web Store
or Edge Add-ons yet, so the browser treats it as an extension you added
yourself. Chrome may remind you about developer-mode extensions when it
starts; that's expected. Firefox only allows signed add-ons, so Firefox isn't
supported in this version.

## Your downloads in a browser

Fetchpath can also show your download list in a browser on this computer, at
`fetchpath.localhost`. It is off until you turn it on: in Settings, under
General, **Web UI**, tick **Show the queue in a browser on this computer**,
then choose **Open in browser** there or in the
notification area icon's menu. `fetchpath web open` does the same from a
terminal. Your default browser opens already signed in; any current Chrome,
Edge or Firefox works.

The page looks like the window and shares its list. From it you can add links
into the folders Fetchpath offers, pause, resume, start now, cancel, retry,
remove, open a download's folder on this computer and see its details.
Everything else stays in the window: approving or denying requests, changing a
download's link, folder or checksum, settings, rules, agents and sharing.

Only this computer can open the page; it is not reachable from your network.
Each **Open in browser** signs one browser in with a link that works once,
within a minute. Sign-ins end when the engine stops, and **Sign out all
browsers** (or `fetchpath web sign-out`) ends them at once; turning the web UI
off does too. Downloads keep running when you close the page, and an open page
keeps the engine running like any other Fetchpath app.

## Settings

Open Settings with the **Settings** button or <kbd>Ctrl</kbd>+<kbd>,</kbd>.
Choose General, Downloads, Integrations, Agents and rules, or Storage and
sharing. Changes save straight away. The footer links to the Fetchpath project
on GitHub.

| Setting | What it does |
| --- | --- |
| Downloads at the same time | 1 to 8. More at once isn't always faster. |
| Total download rate limit | In **Downloads**, set a shared limit in bytes per second. Use 0 for no limit. |
| Active downloads per host | In **Downloads**, cap how many downloads can run from the same host at once. Use 0 to apply only the overall active download limit. |
| Keep free on every drive | **No limit** keeps nothing aside; a download then waits only if the drive truly has no room. Automatic reserves the larger of 5 GiB and 5 % of the drive. A download that would cross it waits, shown as **Waiting for disk space** under **Needs attention** with what to do (free space, or change this limit), and starts by itself when there is room; a running file download stops at its saved progress and continues later. Video, audio and torrents are checked at start only. A drive whose free space cannot be measured has no reserve enforcement. |
| Name and Always on | The name this Fetchpath shows everywhere, and **Always on**: keep it running in the background with no window open, start it when you sign in, and keep the computer awake while downloads run. It is not a Windows service: after a restart it runs only once you sign in. |
| Default save folder | Where new downloads and links from your browser go. |
| Retry connection problems automatically | Retries only network and server trouble, up to the number of attempts you choose. Problems that need you, such as a file that already exists or an expired sign-in, always wait for you. |
| Video and audio | Sets up `yt-dlp` and `ffmpeg`. |
| Web UI | Shows your downloads in a browser on this computer; **Open in browser** and **Sign out all browsers**. See [Your downloads in a browser](#your-downloads-in-a-browser). |
| Browser extension | Shows whether the browser connection is installed, and helps you add the extension. |
| Rules | Where a new download goes and how, by the site it comes from, its type or its size: a folder, a video quality, a required checksum or a limit on connections. Rules are tried in order and the first that matches decides. **Test a link** says which rule decides and why. |
| Cache | Copies of downloads that matched a checksum, so the same file downloaded again doesn't use the network. Shows how much it holds, sets how much it may keep (the oldest copies go first), and **Clear cache**. Clearing it never touches your saved files. |
| Paired computers | Lets your own computers give each other files downloaded with a checksum from a link that needed no sign-in. **Show a pairing code** on one, then on the other choose **Pair with a computer that shows a code** and enter its address and code; each shows the other's fingerprint so you can compare them. Sharing stays off until you turn it on, and **Remove** unpairs a computer at once. When a paired computer on the same network is sharing, a download with a checksum is taken from it first, checked, and its row says **From your paired computer**. |
| Public links | Lets you send one file to someone with no Fetchpath, through a tunnel you run (Cloudflare Tunnel, Tailscale Funnel) or your own relay (docs/user/RELAY.md: save its address, then its key under "Use my own relay"). Enter the https address, then **Make a test link** and open it on a phone using mobile data, with Wi-Fi off; links stay off until that test download works. **Share a file…** then makes a link that works once, shown only at that moment with a QR code, and the file stays locked until it is used up, expires or you **Revoke** it. Links are lost when the engine restarts. Only you can make them, not an agent. The command line guide says what the tunnel provider can see. |
| AI agents | The folders each agent may save into, its largest download and downloads an hour, and **Revoke access**. **Automatic** skips size, hourly and torrent discovery approvals inside those folders; saving elsewhere still asks. It never permits credentials, overwrites or sharing changes, and upload still needs approval. |
| Keep running in the notification area | Whether closing the window keeps its icon in the notification area. Downloads continue either way. |
| Ask before removing a finished download | A confirmation before **Remove**. |
| Power mode | Adds a statistics panel and per-download details. Nothing else moves. |
| Appearance | Match Windows, Light, Dark or High contrast. |
| Density | Comfortable or Compact row spacing. |

Everything works with the keyboard alone. Press **Keyboard help** for the
shortcuts.

## Requests from AI agents

Choose **AI agents (MCP)** in setup, then connect hosts from **Settings →
Agents and rules** (or run `fetchpath agent-setup add --detected` /
`fetchpath agent-setup add <HOST>` for Codex, Claude Code, Claude Desktop,
Cursor, VS Code, Windsurf, or Gemini CLI; or `fetchpath agent-setup snippet`
for any other MCP client).
Restart the host, check its MCP connection, and approve Fetchpath's tools in
the host when prompted. Connecting grants no download access; choose folders
separately in **Settings → Agents and rules** or with `fetchpath agents grant`.
See [guided setup](CLI.md#guided-setup) for conflicts,
removal and other MCP clients. Codex's actual download flow is checked;
Claude Code connection and discovery are checked, with its current
model-driven download test deferred by the owner.

An AI agent connected through `fetchpath mcp` (see [CLI.md](CLI.md#ai-agents-mcp))
downloads into the folders you give it in Settings without asking. Anything
else it asks for appears in the list as **Waiting for approval**, with the
agent's name and why it asks; Fetchpath announces it, and it shows under
**Needs attention**. **Approve** lets it download; **Deny** cancels it and the
agent is told. Nothing is downloaded while it waits. Taking a folder away or
revoking an agent in Settings sends its unfinished downloads there back to
waiting. An unanswered request expires after seven days and is cancelled;
retrying asks again. Automatic mode is an explicit choice for that agent,
and requests outside its granted folders still wait.

These controls assume no malicious program already runs as your Windows user.
They protect the download API; an agent host with shell access already has
the same file access as you. Every listener is optional and off until you
turn it on: the [web UI](#your-downloads-in-a-browser), on this computer
only, where a signed-in browser cannot approve requests; LAN sharing between
paired computers; and public links to your files, through a tunnel or relay
you run. There is no remote-control listener.

## Download speed

Open a download's **Details** to see its **Priority** and **Rate limit**.
High-priority downloads get scheduled ahead of lower-priority ones when a
slot opens. Enter a rate in bytes per second, or 0 to use the overall limit
alone. Changes apply as you make them. For Hugging Face downloads, **Properties**
shows whether the engine used Xet or pinned HTTP when that information is available.

Speed depends on the website and your connection. More connections cannot
remove a limit shared by the whole download. Fetchpath makes no blanket
promise to beat your browser. The [development comparisons](../development/ADAPTIVE-HTTP.md#tool-comparisons-fp-163-29-november-2026)
show the full engine against curl, aria2, wget2 and Chrome, with the settings,
connections used and slower cases. They do not describe every website or
promise the same result from the released installer.

## The command line

The installer also adds a `fetchpath` command. Open a **new** terminal and run:

```powershell
fetchpath download https://example.com/file.zip
```

Run `fetchpath` on its own for the interactive terminal: your downloads
above a prompt where you paste links, and `/` commands to pause, resume,
cancel or change them. Both work on the same list as the window, so a download added in
one shows in the others.

**Rules** (in Settings, or `fetchpath rules`) apply however a download is
added: from this window, your browser, the command line or an AI agent. In
**Add download**, the rule that decides is named under the file name with its
reason, and its folder is proposed; a folder you choose yourself always wins.
A link from your browser that a rule requires a checksum for opens in **Add
download** so you can paste it.

See [CLI.md](CLI.md) for everything it can do, including connecting an AI
agent.

## Uninstalling

Use **Settings → Apps → Installed apps** in Windows, find Fetchpath, and
choose **Uninstall**. On the uninstaller's confirmation page, tick **Delete the
application data** only if you also want Fetchpath's own data removed: your
download list and history, settings, rules, agent access and its secrets,
terminal preferences, media tools, caches, the browser connection's inbox and
the app's web storage. It starts unticked; leave it so if you're reinstalling,
and your list will still be there. If you reinstall over version 0.1.0 and
are offered "uninstall first", leave the box unticked.

**Files you downloaded are never removed**, wherever you saved them, and
nothing else on your computer is touched. If a folder Fetchpath keeps its data
in has been replaced by a shortcut-like link (a junction), it is left alone.
To remove the data by hand, delete the `app.fetchpath.desktop` folder inside
`%APPDATA%` and the one inside `%LOCALAPPDATA%`. A silent uninstall keeps the
data; add `/DELETEAPPDATA` to remove it.

If downloads are still running, the uninstaller stops Fetchpath first.

The uninstaller also removes the browser connection, MCP registrations created
or explicitly adopted by guided agent setup, the `fetchpath` command from your
PATH and, if you turned it on, starting at sign-in. Remove the extension from
your browser yourself on its extensions page.

Agent connections are removed even when you keep application data. User-modified
or manually created host entries are preserved; follow any cleanup warning and
remove them from the host yourself. A configuration cleanup error stops removal
while Fetchpath is still installed, so you can resolve the error and retry.
See [agent setup and removal](CLI.md#guided-setup).

A silent uninstall that could not remove the application data (when requested with
`/DELETEAPPDATA`) exits with code **3**: Fetchpath is removed, the leftover data is
listed in `%TEMP%\fetchpath-uninstall.log`, and you delete the folders yourself.

## When something goes wrong

| What you see | What to do |
| --- | --- |
| **SmartScreen warning** when installing | See [Install](#install). |
| **"saved by a newer version of Fetchpath"** | You opened an older Fetchpath after a newer one. Your list is shown but not changed, and nothing downloads. Install the newer version again to carry on. |
| **The download queue is damaged and read-only** | Stop the engine. In its data folder, keep `queue-v1.sqlite3` and `queue-v1.sqlite3-wal` (if present) together when making a recovery copy. To recover, restore a known-good backup before starting the engine again. |
| **"already exists"** | Fetchpath never overwrites. Choose **Choose new path**, or rename or move the old file. |
| **"Edit link" / "Refresh source"** | The link has expired or stopped working. Get a fresh link from the website and paste it. |
| **"Send again from browser"** | The download needed your browser sign-in, and it has expired. Send the link from your browser again. |
| **Connection or server errors** | Choose **Retry**. Turn on automatic retry in Settings to have Fetchpath retry these for you. |
| **Checksum doesn't match** | See [Checking a download against a checksum](#checking-a-download-against-a-checksum). |
| **"Media tools are not set up yet"** | Open **Settings → Integrations → Video and audio** and choose **Download and set up**. |
| **Send link to Fetchpath is missing** | Check the extension is added and turned on in your browser's extensions page, and that **Settings → Integrations → Browser extension** shows a check mark. |
| **The toolbar popup says "Fetchpath isn't answering"** | Fetchpath must be installed with its installer on this computer. Reinstall it, then close and reopen the popup. |
| **The `fetchpath` command isn't found** | Open a new terminal after installing. If it still isn't found, your PATH was too long to change safely; add `%LOCALAPPDATA%\Fetchpath` to it yourself. |
| **A download doesn't resume after a restart** | The website may not support resuming, or the file changed. Fetchpath starts again rather than joining two different files. |

Your download list and settings live in `%APPDATA%\app.fetchpath.desktop`.
If the settings file is ever damaged, Fetchpath starts from its defaults and
tells you so in Settings.
