// Keeps the repository's shape honest: every tracked component is named in the
// repository map, every relative documentation link resolves, the Cargo
// workspace lists only directories that exist, and nothing tracked lives in the
// ignored scratch areas.
//
// Retired spikes and moved documents are the usual way these drift; each check
// names the offending path so the fix is obvious.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));
const read = (relative) => readFileSync(path.join(root, relative), 'utf8');

// Tracked files plus untracked files that are not ignored, so a new component
// is checked before its first commit.
const files = execFileSync('git', ['ls-files', '--cached', '--others', '--exclude-standard'], { cwd: root, encoding: 'utf8' })
  .split('\n')
  .filter(Boolean)
  .filter((file) => existsSync(path.join(root, file)))
  // Per-user agent settings are local configuration, not a component.
  .filter((file) => !file.startsWith('.claude/'));

// Directories whose children are separate components rather than one area.
const grouped = new Set(['adapters', 'apps', 'crates', 'docs', 'extensions', 'tests', 'tools']);

function components() {
  const found = new Set();
  for (const file of files) {
    const parts = file.split('/');
    if (parts.length === 1) continue;
    found.add(grouped.has(parts[0]) ? `${parts[0]}/${parts[1]}` : parts[0]);
  }
  return [...found].sort();
}

test('every tracked component is named in the repository map', () => {
  const map = read('docs/architecture/REPOSITORY.md');
  const missing = components().filter((component) => !map.includes(`\`${component}\``));
  assert.deepEqual(missing, [], 'add these to docs/architecture/REPOSITORY.md or remove them');
});

test('relative links in Markdown resolve', () => {
  const broken = [];
  let checked = 0;
  for (const file of files.filter((name) => name.endsWith('.md'))) {
    const text = read(file).replace(/```[\s\S]*?```/g, '');
    for (const [, raw] of text.matchAll(/\[[^\]]*\]\(([^)\s]+)\)/g)) {
      const target = decodeURIComponent(raw.split('#')[0]);
      if (!target || /^[a-z][a-z0-9+.-]*:/i.test(target)) continue;
      checked += 1;
      if (!existsSync(path.resolve(root, path.dirname(file), target))) broken.push(`${file} -> ${raw}`);
    }
  }
  assert.ok(checked > 0, 'expected to check at least one link');
  assert.deepEqual(broken, []);
});

test('the Cargo workspace names only existing packages', () => {
  const manifest = read('Cargo.toml');
  const list = (key) => {
    const match = manifest.match(new RegExp(`^${key}\\s*=\\s*\\[([^\\]]*)\\]`, 'm'));
    return match ? [...match[1].matchAll(/"([^"]+)"/g)].map(([, entry]) => entry) : [];
  };
  const members = list('members');
  assert.ok(members.length, 'expected workspace members');
  for (const member of members) {
    assert.ok(existsSync(path.join(root, member, 'Cargo.toml')), `workspace member ${member} has no Cargo.toml`);
  }
  for (const excluded of list('exclude')) {
    assert.ok(existsSync(path.join(root, excluded)), `workspace excludes ${excluded}, which does not exist`);
  }
});

test('nothing is tracked in the ignored scratch and build areas', () => {
  const tracked = execFileSync('git', ['ls-files', '--', 'work', 'target'], { cwd: root, encoding: 'utf8' }).trim();
  assert.equal(tracked, '');
});

test('package scripts run files that exist', () => {
  const { scripts } = JSON.parse(read('package.json'));
  for (const [name, command] of Object.entries(scripts)) {
    for (const [, script] of command.matchAll(/node\s+([\w./-]+\.m?js)/g)) {
      assert.ok(existsSync(path.join(root, script)), `script ${name} runs missing ${script}`);
    }
  }
});

// Two owners of one queue corrupt it (engine platform design §9). The engine
// is the only owner; the desktop app is its client (FP-055). That is made a
// build fact: nothing the desktop links, directly or through its path
// dependencies, is the session crate, so it cannot construct a queue. Its
// sources also never reach the engine's lock file.
function pathDependencies(manifestDir) {
  const text = read(path.join(manifestDir, 'Cargo.toml'));
  const found = [];
  let section = '';
  for (const line of text.split(/\r?\n/)) {
    const header = line.match(/^\s*\[([^\]]+)\]/);
    if (header) { section = header[1]; continue; }
    if (/dev-dependencies/.test(section) || !/dependencies/.test(section)) continue;
    const dependency = line.match(/path\s*=\s*"([^"]+)"/);
    if (dependency) found.push(path.posix.normalize(path.posix.join(manifestDir, dependency[1])));
  }
  return found;
}

test('the desktop app never owns the queue', () => {
  const seen = new Set();
  const pending = ['apps/desktop/src-tauri'];
  while (pending.length) {
    const dir = pending.pop();
    if (seen.has(dir)) continue;
    seen.add(dir);
    pending.push(...pathDependencies(dir));
  }
  assert.ok(seen.has('crates/fetchpath-protocol'), 'the walk should reach the protocol crate');
  assert.ok(!seen.has('crates/fetchpath-session'), 'the desktop links fetchpath-session, which can build a queue');
  assert.ok(!seen.has('crates/fetchpath-core'), 'the desktop links fetchpath-core; route inspection/transfer through the engine');
  assert.ok(!seen.has('crates/fetchpath-http'), 'the desktop links fetchpath-http; route network calls through the engine');
  assert.ok(!seen.has('adapters/media'), 'the desktop links adapters/media; route media helper setup through the engine');
  const sources = files.filter((file) => file.startsWith('apps/desktop/src-tauri/src/') && file.endsWith('.rs'));
  assert.ok(sources.length > 0);
  for (const file of sources) {
    assert.ok(!/instance\.lock|\block_path\s*\(/.test(read(file)), `${file} reaches the engine's lock`);
  }
});

test('the extension ships an unmodified copy of the design tokens', () => {
  assert.equal(read('extensions/browser/tokens.css'), read('design/tokens.css'), 'run node tools/sync-design-tokens.mjs');
});

function transitivePathDependencies(manifestDir) {
  const seen = new Set();
  const pending = [...pathDependencies(manifestDir)];
  while (pending.length) {
    const dir = pending.pop();
    if (seen.has(dir)) continue;
    seen.add(dir);
    pending.push(...pathDependencies(dir));
  }
  return seen;
}

// Engine 2.0 three-plane separation (docs/architecture/REPOSITORY.md):
// protocol stays leaf-only, and data/transport planes never depend upward on
// the control plane (fetchpath-session) or wire protocol.
test('three-plane crate layering holds', () => {
  assert.deepEqual([...transitivePathDependencies('crates/fetchpath-protocol')], [], 'fetchpath-protocol must remain a leaf crate');

  const dataAndTransport = [
    'crates/fetchpath-core',
    'crates/fetchpath-storage',
    'crates/fetchpath-cache',
    'crates/fetchpath-metalink',
    'crates/fetchpath-http',
    'adapters/lan',
    'adapters/media',
    'adapters/providers',
    'adapters/torrent',
  ];
  for (const crate of dataAndTransport) {
    const deps = transitivePathDependencies(crate);
    assert.ok(!deps.has('crates/fetchpath-session'), `${crate} must not depend on control-plane fetchpath-session`);
    assert.ok(!deps.has('crates/fetchpath-protocol'), `${crate} must not depend on wire crate fetchpath-protocol`);
  }

  assert.ok(!transitivePathDependencies('crates/fetchpath-relay').has('crates/fetchpath-session'), 'fetchpath-relay must stay independent of fetchpath-session');
});

// apps/cli hosts both the engine listeners (engine/, remote/, share/) and
// thin clients (CLI subcommands, TUI, MCP). Client surfaces must talk to the
// engine over fetchpath-protocol rather than importing fetchpath_session.
test('CLI client surfaces never reach fetchpath-session directly', () => {
  const clientFiles = files.filter((file) =>
    (file.startsWith('apps/cli/src/tui/') && file.endsWith('.rs')) ||
    [
      'apps/cli/src/queue.rs',
      'apps/cli/src/rules.rs',
      'apps/cli/src/agents.rs',
      'apps/cli/src/inbox.rs',
      'apps/cli/src/sharing.rs',
      'apps/cli/src/web.rs',
      'apps/cli/src/wait.rs',
      'apps/cli/src/when.rs',
      'apps/cli/src/tools.rs',
      'apps/cli/src/setup_cmd.rs',
      'apps/cli/src/agent_setup.rs',
      'apps/cli/src/mcp/mod.rs',
    ].includes(file)
  );
  assert.ok(clientFiles.length > 0, 'expected CLI client source files');
  for (const file of clientFiles) {
    assert.ok(!/\bfetchpath_session\b/.test(read(file)), `${file} imports fetchpath_session; route client operations through fetchpath-protocol`);
  }
});

test('every architecture spec declares a status banner', () => {
  const specs = files.filter((file) => file.startsWith('docs/architecture/specs/') && file.endsWith('.md'));
  assert.ok(specs.length > 0, 'expected architecture specs');
  for (const file of specs) {
    const head = read(file).split(/\r?\n/).slice(0, 10).join('\n');
    assert.match(head, /^>\s*\*\*Spec status:\*\*/m, `${file} is missing a top "> **Spec status:** ..." banner`);
  }
});
