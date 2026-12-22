# Media download integration

FP-014 (integration), FP-039 (pinned helpers), FP-171 (media diagnostics).

## Signed-out checks (FP-171, 21 December 2026)

Inspection and download retain bounded helper warnings in memory. Successful
formats take precedence. When a request fails, the adapter checks the last
error first and uses warnings to explain missing formats. Only fixed messages
reach the client. Verification, account access, Proof of Origin requirements,
player script failures and a missing quality require user action. A rate
limit allows a manual retry but the queue does not schedule one. Fetchpath
does not supply a browser login or a token provider to yt-dlp.

The desktop clears stale quality choices after a failed inspection and keeps
the specific reason visible in the queue. A manual inspection satisfies the
pending automatic check. Changing links, download type or file source
invalidates earlier results, including photo fallbacks.

The media suite and session characterization tests passed. Isolated Chromium
checked stale responses, switching to mirrors, duplicate inspections, the
queue button and error text. A release build in an isolated data directory
with yt-dlp 2026.08.19 returned `verification_required` for the public YouTube
test instead of requesting account access. It listed two video qualities
and audio for a public Instagram carousel and saved slide 3 as a 720 × 960
MP4. Both the VP9 and AAC streams decoded. No account was used.

## User flow

The desktop composer has a **Video or audio** mode. Pasting an HTTP(S) media URL inspects it automatically, and **Inspect again** re-runs inspection on demand. Fetchpath displays only variants returned by the media engine, including an audio-only choice when the source exposes audio (photo pages such as X `/photo/N` auto-detect or fall back to direct image downloads via FP-141, and non-video/auth/unavailable errors classify distinctly via FP-140). A queued media item retains the selected variant identity and label. Immediately before downloading, the adapter inspects the source again and rejects a missing or changed selection rather than silently substituting another quality.

Media and ordinary file downloads share the bounded desktop queue, history, schedule, cancellation, retry, no-overwrite, and restart-recovery paths. An expired session becomes an actionable `refresh_source` failure. Private query values remain redacted and are not persisted.

## Helper boundary

`fetchpath-media` supervises `yt-dlp`, FFmpeg, and ffprobe as untrusted child processes:

- commands receive argument arrays without a shell and `--ignore-config` prevents ambient configuration from changing behavior;
- stdout and stderr are drained with an 8 MiB retention bound per stream;
- inspection has a 60-second limit and downloads have a six-hour upper bound;
- Windows helpers run in a new process group and cancellation terminates the process tree;
- work stays in a unique hidden directory beside the destination;
- ffprobe must confirm positive duration and the expected audio/video streams;
- publication uses a same-volume, create-only hard link, so an existing or racing destination is never replaced;
- the work directory is removed after success, cancellation, or failure;
- helper output and source URLs are not placed in user-facing errors or queue history.

The application discovers tools from `FETCHPATH_YT_DLP` plus `FETCHPATH_FFMPEG_DIR`, from a directory named by `FETCHPATH_MEDIA_TOOLS_DIR`, or from a packaged `media-tools` directory beside the application executable. A tool directory contains `yt-dlp.exe` and either FFmpeg executables directly or in `bin/`. Fetchpath does not invoke helper self-update.

## How it was verified

The production adapter was exercised against the repository's locally generated, non-copyright DASH fixture. Engine inspection returned a 360p video choice and best-available audio choice. The selected video path downloaded separate DASH streams, muxed them to MP4, verified H.264 video plus AAC audio, and published 1,974,606 bytes. The audio path extracted MP3, verified an audio stream, and published 100,812 bytes. Both durations were 12 seconds. Exact hashes and tool identities are in `evidence/media/media-integration.json`.

Automated tests cover variant sorting/deduplication, expected-stream verification, input protocol boundaries, output redaction, helper crash classification, expired-session classification, Windows process-tree cancellation with no publication or retained staging, desktop queue recovery action, and the pre-existing queue/browser contract.

## Limits that still hold

This proves the production integration against lawful local DASH plus the earlier HLS/DASH spike coverage. It does not claim compatibility with arbitrary public sites. 0.1.0 through 0.4.0 shipped without a supported-site corpus, and no particular website is promised. yt-dlp and ffmpeg stay optional pinned downloads and are not part of Fetchpath. Helper updates must remain controlled and compatibility-tested.

## Pinned helpers and guided setup

yt-dlp 2026.08.19 and the GyanD ffmpeg 9.0.2 essentials build are pinned in `adapters/media/media-tools.json` against their publishers' checksum files. The guided setup lives in `adapters/media/src/setup.rs` with its manifest, so the desktop's Settings and the terminal's `fetchpath tools` share one installer and one pin list, with a per-step progress hook. Missing helpers fail with the stable code `media.helper_unavailable` (action `configure_media_tools`). The ignored network test `guided_install_fetches_verifies_and_runs_the_pinned_helpers` passes, and a real terminal guided install fetched and verified both helpers into a scratch data folder; a 360p YouTube download then saved a 28.8 MiB MP4. No public site is promised. See [release readiness](ARCHIVE.md).
