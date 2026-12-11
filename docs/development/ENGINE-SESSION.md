# Engine session

Covers `crates/fetchpath-session` (`FP-048`, `FP-049`, `FP-051`, `FP-054`, `FP-070`, `FP-088`, upgraded to SQLite WAL in `FP-156`). Spec: [engine platform design](../architecture/specs/2026-09-24-engine-platform-design.md) · Contract: [JOB-CONTRACT.md](../architecture/JOB-CONTRACT.md) (D1–D10). Historical per-task migration logs live in git at `0164f5f` ([ARCHIVE.md](ARCHIVE.md)).

## What is built

- **Single-owner session (`Session` + `Engine`):** Owns the queue model, schedules, priority and per-host fairness, automatic retry classification (actions derived from error codes; `internal.*` and uncoded failures are never auto-retried), smoothed rate estimates, history, settings, smart rules, media/torrent/multi-source/compatibility/Xet orchestration, credentialed provenance, inbox offers, share tickets, and browser-inbox ingestion. Has no Tauri or UI dependency.
- **Transactional persistence (`FP-156`):** Incremental queue, command ledger, and durable event persistence in `queue-v1.sqlite3` (SQLite WAL, `synchronous=FULL`, `secure_delete=ON`, 5 s `busy_timeout`, `wal_checkpoint(TRUNCATE)` on clean shutdown). One-way migration from 0.1–0.4 JSON queues (`queue-v1.json` + `engine-v1.json`) leaves schema-3 downgrade-guard stubs.
- **Command ledger, revisions & event streams (`FP-051`):** Mutating commands are deduplicated by `(client_id, command_id)` (including non-`user` principal in the request fingerprint); unseen commands enforce `max_command_age` (10 min) and `max_future_skew` (2 min) with 12-minute retention. Each durable event advances `job_revision`; `expected_revision` mismatches fail with `contract.revision_conflict`. `SubscribeJob` and `SubscribeQueue` replay committed events or return an atomic snapshot boundary; lagging subscribers (>1,024 events) close with `resource.subscriber_lagging`.
- **Principals, agent policy & approvals (`FP-054`, D1/D3–D7):** Enforced by `Engine::execute_as` / `subscribe_as` and `policy.rs`. Agent grants live in `agents-v1.json` (missing/unreadable grants nothing). Out-of-policy requests wait in `awaiting_approval`; running agent jobs crossing size limits stop at their checkpoint and wait for `ApproveJob`.
- **Read-only newer/corrupt queue guard (`FP-070`, `FP-156`):** Opening a queue from a newer schema version starts read-only (`storage.queue_from_newer_version`, action `update_software`) without writing, preparing downloads, or opening browser secrets; a corrupt SQLite store enters `storage.queue_corrupt` read-only mode.
- **Event-driven wakeups (`FP-088`):** Command commits and terminal transfer snapshots signal one coalesced condition variable (`reconcile_locked` runs immediately instead of waiting on a poll tick), while a 250 ms timer samples progress, retries, schedules, and browser captures.

## Verification

- **Characterization & migration (`FP-048`/`FP-049`/`FP-156`):** `crates/fetchpath-session/src/characterization.rs` pins 0.1.0 queue/settings shapes, restart semantics, failure-to-action mapping, rate smoothing, display redaction, and legacy JSON-to-SQLite migration.
- **Engine, policy & guard suites:** `cargo test -p fetchpath-session --locked` (unit, `engine`, `policy`, `compatibility`, `inbox`, `instance`, `lan`, `reserve`, `share` suites) covers idempotency, revision races, compaction/lagging subscribers, principal isolation, approval/withdrawal/size-stop races, newer/corrupt read-only guards, and WAL rollback atomicity.
- **Wakeup latency (`FP-088`):** 5-pair 64 MiB loopback release comparison ([fp088-latency.json](evidence/engine-session/fp088-latency.json)) reduced engine-minus-core overhead from 457.3 ms to 170.5 ms (-62.7%); post-M20 WAL numbers are in [ENGINE-REDESIGN.md](ENGINE-REDESIGN.md).

## Limitations still held

- `SelectMedia`, `RefreshMediaChoices`, replacing an existing file on create, and keeping a partial file on cancel return `contract.unsupported` where not yet implemented.
- Agent size limits are checked on progress samples, so a fast transfer can exceed the limit by one sampling interval (or publish within that interval); media jobs stopped for size restart from zero after approval.
- Agent hourly request rates are tracked in memory and reset when the engine restarts.
- `EngineStatus` counts shown records by saved state when running in read-only newer-queue mode (`QueueStats` may count a record saved as `running` while nothing executes); settings and agent grants are separate files with independent versions.
- Downgrading to a pre-0.5.0 build after SQLite migration is unsupported (guarded by schema-3 stubs). Interrupted shutdown or busy readers can leave WAL frames on disk until a later checkpoint.
