# Fetchpath browser extension privacy

Updated 21 December 2026, including the unreleased post picker. This page describes the Fetchpath extension for
Chrome and Microsoft Edge. It works with the Fetchpath app installed on your
Windows computer.

## What the extension uses

- On installation, reload, browser startup and when you open the popup, the
  bundled extension checks the local connection. Fetchpath keeps the last
  check time and extension build identifier for each browser on this PC.
  This check sends no page addresses, cookies, account or profile identifiers.

- Installing the extension gives it access to all HTTP and HTTPS websites. It
  uses that access to read cookies for an address you send.
- Opening the popup on a recognized social post lets the extension run a
  script in the active tab's main page. It matches publication links and checks
  image and video elements, their addresses, sizes, slide positions and
  visibility. The results stay in memory. Listing items sends no files or
  cookies to Fetchpath. **Copy post link** writes a link to your clipboard
  without reading it. **Pick on page** listens for one click for up to 15
  seconds and intercepts a matching click to send that item. Escape cancels.
  There is no continuous page scanner or automatic carousel navigation.
- **Send selected** and **Pick on page** omit cookies unless you check
  **Use browser session** for that send or pick. This choice resets after
  use. It applies only to cookies allowed for the selected file addresses.
  The native host's encrypted retry storage described below still applies.
  On an explicit Instagram photo send the extension also requests the first
  16 bytes from the media host to check the filename extension. That request
  omits cookies and referrer and refuses redirects.
- On a YouTube watch page, **Use browser session** opens YouTube's own
  download action or the video's More menu. YouTube handles offline viewing.
  This action sends no address or credentials to the native host. Reviewing a
  recognized social post in Fetchpath sends its address without cookies.
- When you send a link, image, page, or video to Fetchpath, the extension reads the selected
  HTTP or HTTPS address and a referring page on the same site when available,
  and sends them straight to the Fetchpath native host on this computer.
  **Ordinary page, right-click and automatic file sends include applicable
  cookies, including sign-in cookies, by default.** Fetchpath uses them to
  download files that need you to be signed in. When the page you are
  on belongs to another site, cookies limited to their own site (`SameSite`) are
  left out. A neighbouring address, such as `media.example.com` on a
  `www.example.com` page, counts as another site. The app does not use
  browser cookies for video extraction.
- To stop this for a website, open the extension popup there and turn off
  **Allow Fetchpath on** that website. The extension then sends nothing
  from its pages and nothing that points to it. The block covers that exact
  address: `www.example.com` and `shop.example.com` are blocked separately, and
  so are its `http` and `https` versions. To send links without cookies, limit the
  extension's site access in your browser's extension settings.
- The extension does not run in private (InPrivate, Incognito) windows.
- **Send downloads to Fetchpath automatically** is off until you turn it on.
  Turning it on in Chrome asks for download and web request access. The
  extension matches recent response addresses and request methods in memory
  to avoid replaying a form submission. It does not request headers or bodies
  for this check. Only eligible downloads send an address and applicable
  cookies to Fetchpath. The extension keeps the original paused until it
  knows the result and tries to resume it on handoff or transfer failure.
  It keeps local routing IDs, start time and handoff state until settlement,
  plus your file type exceptions. The one-time bypass expires in two minutes.
- The extension keeps your blocked sites, automatic-mode choice, and up to
  100 recent handoff results in browser-local storage. Each result includes a
  URL with its query and fragment removed, but its path remains and may still
  be sensitive. It records a cookie count, not cookie names or values.

The extension has no advertising or analytics code and sends no information to
a server operated by the Fetchpath project. The native host protects the full
address and cookies with Windows current-user encryption before keeping them
for a download or retry. Fetchpath contacts the website you selected to get
the file; that website handles requests under its own privacy terms. A failed or
cancelled download keeps its encrypted cookies, so it can be retried, until you
remove it or give it a new link. See the
[user guide](GUIDE.md#sending-links-from-your-browser) for the handoff and
[uninstall](GUIDE.md#uninstalling) options.

You can turn off automatic mode in the extension popup (which also revokes
the download permission), block a site in the popup, limit the extension's site
access in your browser, or remove the extension. Removing
the extension clears its browser-local settings and recent results. Fetchpath's
saved jobs and protected request context are part of the app's data; uninstall
offers to remove that data.
