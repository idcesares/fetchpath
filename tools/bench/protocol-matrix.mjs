import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import http2 from 'node:http2';
import { resolve } from 'node:path';
import { createFixtureServer } from './fixture-server.mjs';

function run(command, args) {
  return new Promise((resolveRun, reject) => {
    const child = spawn(command, args, { windowsHide: true }); let stdout = ''; let stderr = '';
    child.stdout.on('data', data => { stdout += data; }); child.stderr.on('data', data => { stderr += data; });
    child.once('error', reject); child.once('close', code => resolveRun({ code, stdout, stderr }));
  });
}

function bytes(size) {
  const seed = createHash('sha256').update('fetchpath-fixture:protocol-matrix').digest();
  return Buffer.from({ length: size }, (_, index) => seed[index % seed.length] ^ (index & 0xff));
}

function range(value, size) {
  const match = /^bytes=(\d+)-(\d*)$/.exec(value || '');
  if (!match) return null;
  const start = Number(match[1]); const end = match[2] ? Number(match[2]) : size - 1;
  return Number.isSafeInteger(start) && Number.isSafeInteger(end) && start <= end && end < size ? { start, end } : null;
}

async function h2Server(body, etag) {
  const server = http2.createServer();
  server.on('stream', (stream, headers) => {
    const selected = range(headers.range, body.length);
    if (!selected || (headers['if-range'] && headers['if-range'] !== etag)) {
      stream.respond({ ':status': 200, etag, 'content-length': body.length }); stream.end(body); return;
    }
    const payload = body.subarray(selected.start, selected.end + 1);
    stream.respond({ ':status': 206, etag, 'content-length': payload.length, 'content-range': `bytes ${selected.start}-${selected.end}/${body.length}` });
    stream.end(payload);
  });
  await new Promise((resolveListen, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolveListen); });
  const address = server.address();
  return { url: `http://127.0.0.1:${address.port}/fixture`, close: () => new Promise((resolveClose, reject) => server.close(error => error ? reject(error) : resolveClose())) };
}

async function startTlsMatrixServer(client, payloadPath, caPath) {
  const child = spawn(client, ['--serve-tls-matrix', payloadPath, caPath], { windowsHide: true });
  let stderr = '';
  child.stderr.on('data', d => { stderr += d; });
  const info = await new Promise((resolveReady, reject) => {
    let buf = '';
    child.stdout.on('data', chunk => {
      buf += chunk.toString();
      const idx = buf.indexOf('\n');
      if (idx >= 0) {
        try { resolveReady(JSON.parse(buf.slice(0, idx))); } catch (e) { reject(e); }
      }
    });
    child.once('error', reject);
    child.once('exit', code => reject(new Error(`tls matrix server exited (${code}): ${stderr}`)));
  });
  return {
    ...info,
    close: async () => {
      try { child.stdin.end('\n'); } catch {}
      await new Promise(r => {
        const t = setTimeout(() => { try { child.kill(); } catch {} r(); }, 1000);
        child.once('exit', () => { clearTimeout(t); r(); });
      });
    },
  };
}

const outputDir = resolve(process.argv[2] || 'work/fp152-protocol');
await mkdir(outputDir, { recursive: true });
const build = await run('cargo', ['build', '--release', '--locked', '-p', 'fetchpath-http', '--features', 'bench-fixtures', '--bin', 'fetchpath-http-bench']);
if (build.code !== 0) throw new Error(build.stderr);
const client = resolve('target', 'release', process.platform === 'win32' ? 'fetchpath-http-bench.exe' : 'fetchpath-http-bench');
const body = bytes(5 * 1024 * 1024);
const expectedSha256 = createHash('sha256').update(body).digest('hex');
const etag = `"sha256-${expectedSha256}"`;
const payloadPath = resolve(outputDir, 'payload.bin');
const caPath = resolve(outputDir, 'ca.pem');
await writeFile(payloadPath, body);

const h1 = await createFixtureServer({ size: body.length });
const h2 = await h2Server(body, etag);
const tlsMatrix = await startTlsMatrixServer(client, payloadPath, caPath);
try {
  const observed = async file => createHash('sha256').update(await readFile(file)).digest('hex');
  const runCase = async (name, args, expected) => {
    const outFile = resolve(outputDir, `${name}.bin`);
    await rm(outFile, { force: true });
    const res = await run(client, [...args, outFile]);
    if (res.code !== 0) throw new Error(`case ${name} failed: ${res.stderr}`);
    const report = JSON.parse(res.stdout);
    const sha256 = await observed(outFile);
    if (sha256 !== expected) throw new Error(`case ${name} hash mismatch`);
    return { report, outputSha256: sha256, expectedSha256: expected };
  };

  const artifact = {
    schemaVersion: 2,
    purpose: 'Controlled H1/H2/H3 (QUIC) and blocked-UDP fallback negotiation and parity matrix (FP-152, A06).',
    pureRust: {
      http1: await runCase('rust-h1', ['--backend', 'rust', `${h1.baseUrl}/files/stable`], h1.hashes.stable),
      http2PriorKnowledge: await runCase('rust-h2c', ['--backend', 'rust', '--http2-prior-knowledge', h2.url], expectedSha256),
      httpsHttp2: await runCase('rust-https-h2', ['--backend', 'rust', '--ca-pem', caPath, tlsMatrix.httpsH2Url], expectedSha256),
      http3Quic: await runCase('rust-h3', ['--backend', 'rust', '--ca-pem', caPath, tlsMatrix.httpsH3Url], expectedSha256),
      blockedUdpFallback: await runCase('rust-blocked-udp', ['--backend', 'rust', '--ca-pem', caPath, tlsMatrix.blockedUdpUrl], expectedSha256),
    },
    libcurlComparison: {
      http1: await runCase('curl-h1', ['--backend', 'curl', `${h1.baseUrl}/files/stable`], h1.hashes.stable),
      http2PriorKnowledge: await runCase('curl-h2c', ['--backend', 'curl', '--http2-prior-knowledge', h2.url], expectedSha256),
      httpsHttp2: await runCase('curl-https-h2', ['--backend', 'curl', '--ca-pem', caPath, tlsMatrix.httpsH2Url], expectedSha256),
      http3: { attempted: false, reason: 'packaged static libcurl lacks HTTP/3; pure-Rust backend handles QUIC/HTTP/3 natively' },
    },
  };
  const path = resolve(outputDir, 'fetchpath-protocol-matrix.json');
  await writeFile(path, `${JSON.stringify(artifact, null, 2)}\n`);
  process.stdout.write(`${path}\n`);
} finally {
  await Promise.all([h1.close(), h2.close(), tlsMatrix.close()]);
}
