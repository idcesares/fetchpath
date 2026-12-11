# Retired records

Removed on 24 September 2026 (FP-071) because no open task, contract or
release step reads them. Each is intact at commit `5d7299f`; read one with
`git show 5d7299f:<path>`. Finished tasks whose evidence lived here cite this
page.

| Path | Task | What it was |
|---|---|---|
| `docs/development/FOUNDATION-RESULTS.md` | FP-001–003 | Foundation checks and the retired desktop prototype |
| `docs/development/HTTP-BACKEND-SPIKE.md`, `evidence/http-backend/`, `evidence/baseline-http1.json` | FP-004 | libcurl backend spike; decision now in `docs/architecture/PLAN.md` |
| `docs/development/JOB-CONTRACT-REVIEW.md` | FP-005 | Review of the job contract; the contract is `docs/architecture/JOB-CONTRACT.md` |
| `docs/development/BROWSER-HANDOFF-SPIKE.md`, `evidence/browser/browser-spike.json` | FP-006 | Browser handoff spike; production record is `BROWSER-CAPTURE.md` |
| `docs/development/MEDIA-SPIKE.md`, `evidence/media/run.jsonl` and helper version files | FP-007 | Media helper spike; production record is `MEDIA-INTEGRATION.md` |
| `evidence/ui/framework-spike.json` | FP-008 | Tauri 2 vs WinUI 3 raw runs; decision is `docs/architecture/DESKTOP-FRAMEWORK.md` |
| `docs/development/FIRST-DOWNLOAD.md`, `FIRST-DOWNLOAD-REVIEW.md` | FP-009 | First native download and its review, superseded by later records |
| `docs/development/RELEASE-POLISH.md` | FP-026–030 | 0.1.0 polish record |
| `docs/development/RELEASE-READINESS.md` | FP-031, FP-035–039 | 0.1.0 readiness record; the gate is `RELEASE-CANDIDATE.md` |
| `docs/development/ORCHESTRATION.md` | — | Model routing; the part still in force is in `WORKFLOW.md` |
| `docs/development/plans/` | FP-020, FP-048–053 | Implementation plans of finished tasks |
| `evidence/engine-session/fp-049-walkthrough/` | FP-049 | Desktop before/after walkthrough scripts and transcripts |

## FP-071 result

| Measure | Before | After |
|---|---|---|
| Tracked files | 265 | 232 |
| Tracked bytes | 2.83 MB | 2.52 MB |
| `docs/` | 75 files, 752 KB | 42 files, 451 KB |
| `PROJECT.md` + `ORCHESTRATION.md` + `WORKFLOW.md` | 19.9 KB | 8.6 KB |
| `target/` | 45.3 GiB | rebuilt on demand |
| `work/` | 1.4 GB | empty |
| Local branches / worktrees | 8 / 2 | 1 / 1 (all were merged) |

Tests were reviewed and kept: each guards a contract, persisted format or
invariant, and the suites stay fast (326 Rust tests pass with 8 ignored,
235 s including a cold build; 39 Node tests in 8 s). Done tasks' verification
text in the backlog was left as it is, because `tasks.mjs show` reads one
task at a time. The rules that stop this piling up again are in `AGENTS.md`
("Keep the tree small") and [the workflow](WORKFLOW.md).

## FP-087 retirement

`crates/fetchpath-http/src/rounds.rs` and its benchmark-only environment
selector were removed on 30 September 2026. The stream scheduler has passed
its integration gate; the old implementation and its paired evidence remain
in history at `f6053ef`. Round-only Rust API symbols are retired too:
`Scheduler::Rounds`, `Scheduler::from_env`, `TransferLimits::segment_bytes`,
`ContentRange` and `TransferError::RestartSequential`. No persisted or wire
format changes.

## FP-095 retirement

`apps/desktop/public/icon.png` was removed: the window and empty state now draw the Fetchpath mark inline from the design system, and the app icons are generated from `apps/desktop/src-tauri/icons/source.svg`. Legacy colour aliases (`--surface`, `--muted`, `--accent` and the rest) and the duplicated light-theme blocks in `apps/desktop/src/styles.css` are gone; components use only `--fp-*` tokens.

## FP-105 retirement

The 0.2.0 gate evidence was replaced by the 0.3.0 gate on 9 October 2026:
`evidence/release/fp103-gate.json` and `evidence/windows/fp103-clean-install.json`,
`fp103-upgrade.json` and `fp103-agent-installer.json`. They and the 0.2.0
`RELEASE-CANDIDATE.md` remain at tag `v0.2.0`.

## Record consolidation (drift audit, 18 October 2026)

Dated per-task sections were merged into one current-state record each; the old text is at the named commit
(`git show <commit>:<path>`).

- `docs/development/WEB-UI.md` at `7b8a643`: dated verification and FP-107 follow-up sections, review narrative.
- `docs/development/ADAPTIVE-HTTP.md` at `3f4f9ed`: FP-084 baseline and FP-085 rounds-scheduler tables, per-task
  results sections, review transcripts.
- `docs/development/WINDOWS-PACKAGING.md` at `5ed5b0d`: per-task narrative, repeated limits sections.
- `docs/development/DESKTOP-CHECKSUM.md` at `5497d55`: command log and test-count deltas, dated walkthrough section.
- `docs/development/MEDIA-INTEGRATION.md` at `9779b2a`: dated FP-039 follow-up paragraphs.

## Unreferenced Windows evidence (29 October 2026)

`evidence/windows/fp105-agent-installer.json`, `fp105-clean-install.json` and `fp105-upgrade.json` were removed
because nothing in the repository cites them. They remain at `4442a48`
(`git show 4442a48:<path>`).

## Superseded relay proposal (FP-118)

The section "Relay mode design (FP-118, proposed, not built)" of `docs/development/SHARE-RELAY.md` was removed
once the reviewed design ("Relay design (FP-118)") was built: it described a WebSocket transport, an `init`
command and a different HMAC label. It remains at `3e6b2a1`
(`git show 3e6b2a1:docs/development/SHARE-RELAY.md`).

## 0.4.0 / 0.4.1 release gates & structural solidification (11 December 2026)

- `docs/development/RELEASE-CANDIDATE.md` retired the `0.4.0` (`FP-113`) and `0.4.1` (`FP-114`) gate sections once `0.5.0` shipped; both remain intact at tag `v0.4.1` (`git show v0.4.1:docs/development/RELEASE-CANDIDATE.md`).
- `docs/development/ENGINE-SESSION.md` consolidated its historical `FP-048`/`FP-049`/`FP-051`/`FP-070`/`FP-088` per-task migration logs into one current-state record; the full historical log remains at `0164f5f` (`git show 0164f5f:docs/development/ENGINE-SESSION.md`).
