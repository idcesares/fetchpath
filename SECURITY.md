# Security

## Reporting a vulnerability

Report privately through
[GitHub's private vulnerability reporting](https://github.com/idcesares/fetchpath/security/advisories/new),
not in a public issue. Say what you found, the version, and the steps to
reproduce it. You should hear back within a week; a fix and an advisory
follow once the report is confirmed.

Only the latest release receives security fixes.

## In scope

- A download saved as something other than what was asked for: a checksum
  mismatch accepted, a resume that joins two different files, or a file
  replaced or written outside its folder.
- The engine's pipe (on Linux its Unix socket, private run folder and peer
  user check) and its secret, the browser native host, and the
  installer's handling of the engine, PATH and user data.
- The headless installer (`tools/install/install.ps1`): release download and checksum verification, and what it installs, connects or grants.
- Instance identity across reconnection, and guided agent-host configuration
  ownership, recovery and removal without changing unrelated host settings.
- The agent boundary: `fetchpath mcp` acting beyond the folders, limits and
  approvals the person granted, reaching credentials, settings, rules or
  sharing, or page text steering an agent unmarked.
- Paired computers: pairing without the code, sharing without consent,
  serving files that were not shared, or content accepted without its
  checksum.
- The loopback web UI listener: reachable while it is off, from another
  computer or from a page on another site (host, origin or cookie checks), a
  sign-in link used twice or after a minute, a browser session doing more than
  viewing and submitting downloads, or a session or link written to disk or
  logs in readable form.
- The public share listener (`fetchpath share`, the desktop's Public links): it
  answering on a port the person did not store, from another computer, or for
  anything but `GET /s/<id>`; a link used more than once, after it expired or
  was revoked, for a file that changed, or without the setup test having
  passed; a file name, hash, link key or link in a response or log, or in a
  file on disk other than the QR image the person chose to save (the desktop's
  save dialog, or `--qr` on the command line); an agent or remote session creating a link; or a shared file replaced
  while its link lives. Out of scope: a tunnel or proxy vendor that
  terminates TLS and serves a modified page (see `docs/development/SHARE-RELAY.md`).
- The share relay (`fetchpath-relay`, the only internet-facing listener Fetchpath ships): an engine without the enrollment key being accepted, or told why it was refused; a path other than `GET /s/<id>` being routed; a link reaching an engine that did not announce it; a header added or rewritten in transit; a path, id, header, key or body byte in a log; the key sent over the wire or written outside the state directory with owner-only permissions; or an unauthenticated peer holding more than a bounded number of connections. On the engine: the enrollment key appearing in a reply, event, snapshot, log, setting or the UI, being stored unsealed, or being set by an agent or remote session (`ConfigureRelay` is the person's alone). Out of scope: the relay's owner serving a modified page, since the relay terminates TLS (see `docs/user/RELAY.md`).
- Media helpers run without the pinned digest matching.
- Torrent metadata that escapes the chosen folder, peer discovery (for an agent, browser capture or speed profile) or uploading
  without the person's consent, or a torrent marked complete before its files
  are checked and published safely.
- HTTP download redirects exposing source credentials or cookies to another origin.
- FTP, FTPS, and SFTP credential registration over the local engine pipe.
  This includes acceptance from a non-user principal, URL userinfo,
  and disclosure of the sealed request or its plaintext in the queue database,
  command ledger, events or logs. DPAPI uses a separate domain for IPC and disk
  storage. FTPS certificate and SFTP host-key verification are in scope.
- The LAN identity seed and relay enrollment key at rest: DPAPI on Windows;
  on Linux AES-256-GCM under a random key held in the Secret Service. A sealed
  file readable without that keyring entry, or any cleartext write when no
  keyring is available, is in scope.
- Secrets or private URLs written to logs.
- The SQLite queue uses `secure_delete=ON` and attempts to truncate its WAL at
  clean shutdown. On legacy migration, Fetchpath strips URL userinfo from the
  temporary JSON backups, removes the old `.bak` files, and replaces the live
  legacy files with version guards. The next clean open removes the migration
  backups. An interrupted shutdown or a busy reader can leave WAL frames on disk.

## Dependency validation

Release checks include dependency advisories and secret scanning. These checks
complement boundary tests and review; they do not guarantee that no flaw exists.
The release record documents known advisories and their assessed applicability.
SFTP RSA private-key authentication is disabled. It was turned off for the RSA
timing advisory (RUSTSEC-2023-0071); the patched `rsa 0.10.0` is now in use, and
enabling it again is a separate decision. Password and non-RSA key
authentication remain available, as does RSA public server-key verification.

## Out of scope

- A malicious program already running as the same Windows user; Fetchpath
  does not defend against it. This includes one that borrows an agent's name:
  an agent name is a label for the person's grants, not a credential.
- SmartScreen and Smart App Control warnings about the unsigned installer.
- Whether a particular website works with `yt-dlp`, and flaws in `yt-dlp`
  or `ffmpeg` themselves; report those upstream.
