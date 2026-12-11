# Fetchpath domain glossary

Canonical domain terms for Fetchpath. Keep this file free of implementation details; behavioral contracts live in [JOB-CONTRACT.md](JOB-CONTRACT.md) and component ownership lives in [REPOSITORY.md](REPOSITORY.md).

## Top-level aggregates

- **Job**: User or agent intent to acquire content from outside Fetchpath (`file`, `media`, `torrent`, `mirrors`, or `provider`). Has a stable `job_id`, lifecycle state, and policy.
- **Offer**: A same-machine handoff of an existing file from one principal to another through the inbox. Not a scheduled download job and never enters `awaiting_approval`.
- **Share**: A time-bounded, single-use, revocable encrypted outbound link to an existing file owned by the local user.

## Acquisition model

- **Object**: The desired byte sequence a job aims to produce, carrying expected identities and representation context.
- **Source**: One concrete way to obtain an object's bytes (a URL, mirror, magnet, or provider path) with its own validators and credential reference.
- **Attempt**: One temporary execution of probing, fetching, inspecting, verifying, muxing, or publishing. Never resumed across process restarts.
- **Reservation**: A bounded lease for a specific work unit (byte range, piece, or media component) bound to an attempt and work generation.

## Versioning & safety

- **Job Revision**: Client-visible optimistic-concurrency version of a job. Advances on every durable event; prevents silent concurrent overwrites.
- **Work Generation**: Execution fence that advances whenever accepted bytes or output identity may change (cancellation, source replacement, incompatible restart), revoking older callbacks and writes.
- **Publication Fence**: The irreversible point where validated staged bytes become the published destination file without silently overwriting an existing path.
- **Integrity Outcome**: The truthful status of received bytes — `verified_expected` (matched a trusted digest), `consistent_source` (matched a strong source validator only), `downloaded_observed` (local digest recorded with no trusted expectation), `verification_failed`, or `not_applicable`.
- **Credentialed Provenance**: Immutable taint recorded on any output acquired using cookies, credentials, userinfo, or a referer. Credentialed outputs are never cached for reuse, offered, or shared.

## Actors, topology & architecture

- **Principal**: The identity acting on Fetchpath — `user` (the local person), `agent:<name>` (an AI agent under granted policy), `device:<id>` (an enrolled/loopback browser session), or `browser` (capture bridge).
- **Engine**: The single-owner background OS process that hosts the session and serves all clients over one versioned protocol.
- **Session**: The logical state machine and persistence owner inside the engine (replaces the older term *coordinator*).
- **HF Hub**: Hugging Face Hub (model and dataset repositories). Avoid bare *hub* when referring to the local always-on mode (`fetchpath hub`) or the deferred **remote host** (S2–S4).
- **Seam**: An architectural interface between modules (e.g., transport backend or protocol client) where adapters can vary.
- **Boundary**: A security or trust perimeter (agent policy boundary, origin credential boundary, publication fence) that enforces isolation.
