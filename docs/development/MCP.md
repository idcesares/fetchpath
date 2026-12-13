# Agents through MCP

FP-065 (the server), FP-066 (access and approvals) and FP-067 (the attack
on the boundary). Source: `apps/cli/src/mcp`, `apps/cli/src/agents.rs`, the
desktop's queue and Settings; the boundary itself is the engine's
(`crates/fetchpath-session`).

## What exists

`fetchpath mcp [--agent NAME] [--tools SET]` serves the Model Context Protocol over stdio
with the official Rust SDK, `rmcp`, 3.12.1 in `Cargo.lock` (3.4.1 was chosen 27 September 2026 from its
crates.io record and docs: published 23 September, spec revision
2026-07-28, Apache-2.0; built without default features, with `server`,
`macros` and `transport-io`; it added four crates then, tokio being linked
already). Standard output carries only protocol messages.

- **Principal & automatic identity.** Every tool call connects to the engine (starting it if
  needed) as `agent:NAME`, so the engine enforces grants,
  size and rate holds, credential and replacement refusals, and job
  ownership exactly as for any agent client. When `--agent` is omitted, the
  server normalizes the MCP host's `initialize` `clientInfo.name` into a valid
  `AgentName` (falling back to `agent`), so generic configs need no
  host-specific arguments. The MCP layer only shapes what the agent sees.
  Engine calls run on tokio's blocking pool.
- **Tools & modular toolsets.** `--tools` selects exposed groups (`all` by
  default, or a comma-separated subset of `core`, `repository`, `inbox`) so
  hosts can keep prompt context tight:
  - `core`: `get_access` (resolved name, granted folders, limits, automatic
    mode, active toolsets), `download` (url, folder, file_name, kind
    auto|file|media|torrent, quality, sha256, discover_peers and upload, wait,
    timeout_seconds), `inspect_link` (also hints Hugging Face repos),
    `list_downloads`, `get_download`, `wait_for_download`, `pause`, `resume`
    (a failed download is retried), `cancel`, `resolve_conflict` (safe rename
    via `ChooseNewPath`, never replaces), `refresh_source` (fresh non-credential
    URL to resume from checkpoint), `search_history`.
  - `repository`: `inspect_repository` and `download_repository` (pinned public
    Hugging Face repos with per-file stated SHA-256 and optional `files`
    subset, subject to normal agent policy per file).
  - `inbox`: `offer_file`, `list_inbox`, `accept`, `decline`.
- **MCP Resources.** Advertises `capabilities.resources` with read-only live
  views (`fetchpath://access`, `fetchpath://downloads`, `fetchpath://inbox`
  when enabled) plus `fetchpath://guide` (on-demand playbook). All resource
  payloads apply the same grant redaction and `untrusted` framing as tools.
- **Schemas from protocol types.** Inputs and outputs derive `JsonSchema`
  and embed protocol types (`JobId`, `JobState`, `JobKind`, `JobFilter`,
  `ApprovalReason`, `IntegrityOutcome`, `LinkKind`, `WaitingReason`);
  schemars' non-standard numeric formats (`uint64` and so on) are stripped,
  since hosts' validators warn about them.
- **Event-driven progress.** A wait attaches to a running engine (never
  restarting a stopped engine) and subscribes to `Command::SubscribeJob`
  instead of polling, ending immediately when the job settles, times out (120 s
  default, 1800 s max), or is cancelled. Sends `notifications/progress` with
  bytes and total when a progress token was given; progress never goes
  backwards and carries Fetchpath's own size text only. At most 16 waits run at
  once.
- **What an agent is shown** (`view.rs`). Text from outside (file name,
  source link without query or user info, format labels, problem text,
  page titles, content types, media formats) sits under `untrusted`;
  instructions and tool descriptions say to treat it as data. A destination
  or saved path, and a job's problem text (which can name paths), appear
  only when `inside_grants` (the engine's own check, links and junctions
  resolved) places the destination in a granted folder; the agent
  reads its grants with `GetAgentPolicies`, which answers an agent with its
  own entry only (contract D3). Integrity carries the outcome, the expected
  and observed SHA-256 and a meaning that never claims the publisher.
  Awaiting approval carries the reasons and an explanation to relay. A
  tool error outside the input, policy and contract families is
  labelled as untrusted detail. An agent's history search matches a
  destination's folders only inside its grant, elsewhere just the file name
  (engine, `Command::History`), so searching cannot spell out a hidden
  path.

## Access and approvals (FP-066)

- **Engine.** Changing or removing an agent's access re-checks its
  unfinished downloads (queued, scheduled, running, paused, waiting for a
  source, failed with a retry due): any whose destination is outside the
  new folders waits for approval again, a running one stopped at its
  checkpoint as a size stop is (contract D4). Revoking removes all folders.
- **Command line & TUI.** `fetchpath agents [list | mode NAME|--all
  ask|scoped|auto|full | grant NAME FOLDER... | revoke NAME [FOLDER...] |
  limit NAME --size S --per-hour N | auto NAME on|off]` (folders must exist
  and are stored absolute; `--json` prints `AgentPolicies`), interactive
  `/agents` menu in the TUI, and `fetchpath approvals [--json]`, worded as the
  terminal's approval card.
- **Permission modes.** Every agent policy has a harness-style permission mode
  (`ask`, `scoped` default, `auto`, or `full_access` — opt-in by `user` only,
  never enabled by installers or MCP). `ask` requires approval for every
  download while preserving saved folders/limits; `scoped` allows granted
  folders up to size/hourly limits; `auto` lifts size, hourly, and torrent
  peer-discovery holds inside granted folders; `full_access` bypasses all
  download approval prompts anywhere on disk while preserving hard safety
  invariants (never overwrites existing files, never exposes settings, rules,
  policies, shares, or credentials).
- **Desktop.** A waiting request's card names its agent and why it asks,
  offers Approve and Deny (named for the download), counts under Needs
  attention, and is announced in the assertive region, also when the window
  first sees it (several at once as a count). Other agent downloads say who
  requested them. Settings -> Automation -> AI agents lets the person set
  permission modes directly on connected host rows, apply a mode to all
  connected/configured agents at once, or manage per-agent cards (mode,
  folders, size/hourly limits, and Revoke access).
  stays where the person was after each change.

## Verification

- `mcp::view` unit tests: paths only inside a grant, outside text only under
  `untrusted` (an injected file name, server text and format label checked
  against the rest of the JSON), hash wording, settled and approval text.
- `an_agent_reads_its_own_access_and_no_one_elses` and
  `an_agent_history_search_matches_hidden_folders_by_file_name_only`
  (`fetchpath-session/tests/policy.rs`); the view test also checks that an
  error naming a hidden path is left out.
- `apps/cli/tests/mcp.rs`: a scripted MCP client runs `fetchpath mcp` against
  a real engine: initialize (server name, tools capability, instructions),
  the nine tools each with object input and output schemas and no numeric
  formats, the protocol's `JobFilter` values in `list_downloads`;
  `inspect_link`; `download` with wait inside the grant (saved path, bytes,
  observed-hash wording, at least two progress notifications for its token
  with the total, no outside text in them); a request for another folder
  held for approval with no path shown; a link with credentials refused
  without echoing the password; a traversal file name refused; the person's
  own download invisible to list; get by id prefix, wait on a finished job,
  history search, withdrawing a request, an unknown id; a bad agent name
  exits 2 with nothing on stdout.
- Real agent host, 27 September 2026: Claude Code 2.1.283 headless
  (`claude -p`, Haiku, `--mcp-config` with only this server,
  `--strict-mcp-config`) in a scratch data folder that granted one folder to
  `claude-code`, against a local server. It called `download` with wait
  twice and saved a 300,000-byte file (bytes compared) and a small one into
  the grant, relayed the saved path, the observed SHA-256 and that it proves
  what arrived and not the publisher, and a third request into another
  folder came back awaiting approval with nothing written there. Cost
  $0.04. That run found the numeric-format warnings (fixed). The server's
  hostile `Content-Disposition` name never reached the agent: like
  `fetchpath add`, `download` names a file from its link. Re-run after the
  review fixes: same outcome, no schema warnings.
- FP-066: `revoking_an_agent_stops_its_downloads_until_the_person_approves_them`
  (narrowing holds only the removed folder's download; revoking stops a
  running 2 MiB download with nothing published; approval finishes it from
  there with the right bytes); `agents_are_granted_limited_and_revoked_from_the_command_line`
  and the `approvals` listing in
  `an_agent_request_is_approved_and_denied_from_the_command_line`
  (`apps/cli/tests/queue.rs`); the desktop view names the agent and reasons
  (`fetchpath-desktop` view tests). `tests/compatibility/windows/ui-agents.ps1`
  on the release build, 27 September 2026, in its own data folder: two
  requests made through `fetchpath mcp` waited; the queue showed "The agent
  harness asks to download this: it would save outside the folders you let
  it use." with Approve and Deny buttons named for each file; the assertive
  region said "2 agent requests wait for your approval"; Approve pressed
  from the keyboard saved all 524,288 bytes and Deny left the other
  cancelled with nothing saved; in Settings the agent name field was named,
  an agent added from the keyboard left focus on its Add folder button, a
  folder granted from the command line appeared with a named Remove, no
  focusable control in the section was unnamed, Save limits stored 5 MiB,
  Remove and Revoke access reached the engine and focus returned to the name
  field. `ui-accessibility.ps1` passed again from an empty data folder (it
  also names every control in Settings); run against a data folder with
  downloads it fails on tab order by design, since it expects the empty
  state.
- Strong review, 27 September 2026, by an independent Opus reviewer that
  derived attacks from the spec (findings and fixes in the commit message):
  no high findings; two medium path leaks (problem text, history search)
  and four low ones (progress going backwards, a connection per poll that
  could restart a stopped engine, history `total`, a double link probe)
  were fixed; tool errors quoting servers are now labelled untrusted.

## Boundary review (FP-067)

27 September 2026. An independent Opus reviewer derived attacks from the
design (section 6 and 8) and contract D1 to D4: injected names and titles,
traversal and links out of grants, size-limit games, credential and cookie
smuggling, self-approval, reading other principals' jobs, sharing and LAN,
flooding, and the D4 re-hold. The lead turned each into a test in the FP-067
section of `crates/fetchpath-session/tests/policy.rs` (with media tests in
`adapters/media` and the session, and a flood test in
`apps/cli/tests/mcp.rs`), confirmed the findings fail before their fix, and
fixed them. A second independent Opus review of the fixes found more, fixed
the same way. Contract D5 records what changed.

| Finding | Severity | Fix | Test |
|---|---|---|---|
| An agent's media download ignored its size limit: the helper's bytes were unknown until it finished | medium | The adapter measures the work folder while the helper runs, which the size stop reads | `an_agent_media_download_stops_at_its_size_limit` |
| A helper writing everything at once got past that sampling (10 of 10 runs in the second review) | medium | A hard byte cap in the adapter, set by the engine as an agent's media job starts: the helper is stopped past it and an output over it is never published; the failure becomes a `size_limit` hold | `a_burst_past_the_byte_cap_is_never_published`, `an_agent_media_burst_past_its_limit_waits_and_approval_lifts_it` |
| A folder part of a destination was unchecked: `CON`, `a:stream`, trailing dots, `\\?\` and `\\.\` paths passed, even inside a grant | low | Every part checked, only drive and share paths (`plain_path`), shared with rule folders and the default folder | `destinations_are_refused_when_any_part_is_not_a_plain_name`, `a_rule_folder_must_be_one_downloads_can_be_saved_in` |
| An agent could name a download so the approval card showed another name (`invoice` + right-to-left override + `txt.exe` read as a text file) | medium | Reordering and line-breaking characters refused in every part; joiners Persian, Indic and emoji names need are kept (the first fix refused them; the second review caught it) | `a_destination_cannot_disguise_itself_on_the_approval_card` |
| `CONIN$`, `CONOUT$` and superscript `COM`/`LPT` names were not reserved; line separators passed through names; a name cut at 200 characters could end in a dot | low | Engine, `safe_file_name` and the browser inbox share the list; separators become `_`; cut before trimming | `server_names_cannot_be_devices_break_lines_or_end_in_a_dot`, `page_chosen_names_cannot_be_devices_or_disguised` |
| `EngineStatus` showed an agent the queue's event cursor and connected clients; its job streams carried the engine-wide cursors | low | Zero for agents; an agent's stream numbers its own items | `engine_status_tells_an_agent_nothing_about_others`, `an_agent_job_stream_counts_only_its_own_events` |
| The media watcher could spin forever if the helper call panicked | low | A drop guard ends it | (code) |

Attacks that held, now regression tests: credentials in other spellings
(percent-encoded, upper-case scheme, IPv6, bare token) refused to create
and to look at; cancelling and asking again does not reset the hourly rate;
seventeen waits at once refuse one and finish sixteen, and a megabyte of
link is an error while the server carries on. Already covered by earlier
tests and confirmed by reading: the allow-list (settings, rules, access,
approvals, batches, queue streams, shutdown refused), ownership answering
`unknown_job`, the ledger keyed by principal, holds that retry and new links
cannot shed, the D4 re-hold's states and serialization, traversal and
canonical grants, create-only publication, and no HTML sinks in the desktop.

Residual risks, with reasons:

- A link or junction made inside a granted folder after a download starts
  can carry its write outside the grant: grants are checked at creation,
  start (FP-112), retry, and access changes, not again at publication. Doing
  so needs a filesystem write as the same user, which the design places out of
  scope (an agent host with a shell already has it).
- The approval card's From line shows the link as the agent sent it (query
  and user info removed); its labels, the agent's name and the reasons are
  Fetchpath's own, so it cannot pose as an approval.
- During a video's merge the parts and the output are all in the work
  folder, so the measured size can reach about twice the file's and stop a
  video over half the limit; approval restarts it. This errs toward asking.
- Agent names are not authenticated between agent hosts (same-user scope).
- Three copies of the reserved-name list (engine, command line, browser
  inbox) agree now but are separate.

## Guided host setup (FP-102) & universal linking

`apps/cli/src/agent_setup.rs` drives user-scope MCP registration from a single
declarative `HOSTS` table (`codex`, `claude-code`, `claude-desktop`, `cursor`,
`vscode`, `windsurf`, `gemini-cli`), with a separate
`%LOCALAPPDATA%\FetchpathAgentSetup` ownership inventory.
`agent-setup add <HOST>|--detected`, `remove`, `reconcile`, `cleanup`, and
`snippet` share the same ownership, recovery, and non-grant invariants:
only an explicitly selected or still-matching owned `fetchpath` entry is ever
touched; Codex comments and unrelated TOML/JSON settings survive; conflicts
require explicit `--adopt` or `--replace`; edited entries stop cleanup until
resolved or released with `remove HOST --keep-config`.
`agent-setup status --json` exposes both backward-compatible `codex`/
`claude_code` fields and the full `hosts` catalog plus `universal` snippets
(standard `mcpServers` JSON, VS Code `servers` JSON, Codex TOML, CLI commands,
VS Code/Cursor deeplinks, and the portable `skills/fetchpath/SKILL.md` install
command). The desktop Settings UI reads `hosts` and `universal` dynamically
from `agent-setup status --json` with no duplicated host list, offering
one-click Connect/Disconnect, Connect all detected, Grant folder shortcuts,
and copyable snippets for any other MCP host.

The format/location sources checked on 3 October 2026 are the official
[Codex MCP reference](https://learn.chatgpt.com/docs/extend/mcp?surface=cli),
[Codex configuration basics](https://learn.chatgpt.com/docs/config-file/config-basic)
and [Claude Code MCP scopes](https://code.claude.com/docs/en/mcp).
`CODEX_HOME` and `CLAUDE_CONFIG_DIR` overrides are supported; no project
configuration is silently edited. Claude Desktop, VS Code and generic stdio
clients retain documented manual setup/removal.

The isolated registration tests are `apps/cli/tests/agent_setup.rs` (14 passed).
`tests/compatibility/windows/agent-hosts.ps1` drives registered real hosts in
scratch homes, with explicit grants and ungranted requests, and leaves only a
small result suitable for evidence. On 4 October 2026, Codex 0.160.0 loaded the
guided registration, made two actual tool calls, saved 65,536 byte-identical
fixture bytes into its grant, and left the ungranted request awaiting approval;
owned cleanup also passed. The isolated invocation explicitly approved only
the download tool in Codex and forwarded the scratch engine home: Codex filters
ambient environment variables, and `approval_mode=auto` still asks for writes.
Claude Code 2.1.289 loaded its user registration and discovered the tools, but
its saved OAuth session was expired and could not refresh. On 4 October 2026,
the owner deferred further Claude Code testing and accepted the implementation
with its model-driven download flow unvalidated. See
[host evidence](evidence/windows/agent-hosts.json).
`cargo clippy -p fetchpath --all-targets --locked -- -D warnings`, focused
formatting, and the independent boundary review and repair recheck passed.
The final explicit repository Node test list passed all 92 tests; unrestricted
test discovery also traverses copied host-plugin caches in ignored `work/`,
so those unrelated plugin suites were excluded from the repository check.
Close hosts before configuration changes: sidecar locks coordinate Fetchpath
commands, not external host writers; an external compare-to-replace race remains
unsupported. Installer
lifecycle evidence belongs in [WINDOWS-PACKAGING](WINDOWS-PACKAGING.md).

## Sending files (FP-115)

Same machine only. An agent can offer the person a file, and accept files the
person offers it. Nothing is copied until the receiver accepts.

- `offer_file(path | download_id)`: offers the person a regular file inside
  the agent's granted folders, or the saved file of a download the agent made.
  Staged or partial files, anything outside the grants, directories, and
  downloads that used credentials, cookies, a referer or a link with user info
  are refused with `send.not_offerable`; the refusal does not say whether the
  path exists. The recipient is always the person; agent to agent is refused.
- `list_inbox`: offers the agent made and offers addressed to it. The saved
  path shows only inside the agent's grants.
- `accept(id, folder?)`: copies an offer addressed to the agent into a granted
  folder, checks the SHA-256, and never replaces a file. A folder outside the
  grants is refused.
- `decline(id)`: declines an offer addressed to the agent, or withdraws one it
  made while it waits.

The person answers in the desktop app (an inbox card with Accept and Decline;
the browser build has no accept) or with `fetchpath inbox [list]`,
`fetchpath inbox accept OFFER [--to FOLDER]` and `fetchpath inbox decline OFFER`.

If the inbox file is damaged or unreadable (FP-122), the engine starts with an
empty inbox and reports why in `EngineStatus.inbox_notice` (FP-126), to the
person only: it names a local file. The desktop shows it as a dismissible
banner, `fetchpath inbox` prints it on standard error, and `fetchpath engine
status` and the terminal's `engine` line print it. It lasts until the engine
restarts; the damaged file is set aside, so the next start has no notice. The
local web page does not show it. Checked by
`crates/fetchpath-session/tests/inbox.rs`, `apps/cli/tests/queue.rs` and the
desktop UI smoke.

Wording that does not change: the SHA-256 is "computed by the sending
Fetchpath engine ... it does not show who published the original file", and
`agent:<name>` is a label the connecting program declared, not proof of who it
is. An agent can open several offers at once only up to the approval cap, and
offers count against its hourly rate and size limit. Media and torrent outputs
are not offerable in this slice.

## Limitations

- The harness grants a folder from the command line rather than through
  the Windows folder picker, which UI Automation of the webview cannot
  drive. The terminal has `/approvals`, `/approve`, `/deny` and `/agents`;
  access is also changed in Settings or with `fetchpath agents`.
- Settings reads agents when it opens; a change made elsewhere meanwhile
  shows the next time.
- Each tool call other than a wait opens its own pipe connection.
- Claude Desktop and VS Code retain manual configuration examples. Guided
  Codex is verified; the latest Claude Code connection is verified, with its
  actual download unvalidated under the owner's deferral described above.
- A media format label from the helper is untrusted yet is also what the
  agent passes back as `quality`; it is only ever matched against the
  helper's own list.
