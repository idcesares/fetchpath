import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { copyFile, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { spawn } from "node:child_process";
import test from "node:test";

const hostPath = resolve(process.env.CARGO_TARGET_DIR ?? "target", "debug/fetchpath-browser-host.exe");
const caller = "chrome-extension://lfikhkjdpjcjaboanknaabncpkbgoele/";

// The host starts the desktop app that sits beside it after a capture. Run a
// copy from a folder with no app beside it, so the test neither opens a real
// window nor waits on the app holding the host's output pipes.
async function isolatedHost() {
  const binDir = await mkdtemp(join(tmpdir(), "fetchpath-browser-host-bin-"));
  const host = join(binDir, "fetchpath-browser-host.exe");
  await copyFile(hostPath, host);
  return { host, binDir };
}

function invokeHost(host, request, dataDir) {
  return new Promise((resolveResult, reject) => {
    const child = spawn(host, [caller], {
      env: { ...process.env, FETCHPATH_APP_DATA_DIR: dataDir },
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    const stdout = [];
    const stderr = [];
    child.stdout.on("data", (chunk) => stdout.push(chunk));
    child.stderr.on("data", (chunk) => stderr.push(chunk));
    child.on("error", reject);
    child.on("exit", (code) => {
      if (code !== 0) return reject(new Error(`native host exited ${code}: ${Buffer.concat(stderr)}`));
      const output = Buffer.concat(stdout);
      assert.ok(output.length >= 4, "native host returned a framed response");
      const length = output.readUInt32LE(0);
      assert.equal(output.length, length + 4);
      resolveResult(JSON.parse(output.subarray(4).toString("utf8")));
    });
    const body = Buffer.from(JSON.stringify(request));
    const header = Buffer.alloc(4);
    header.writeUInt32LE(body.length);
    child.stdin.end(Buffer.concat([header, body]));
  });
}

test("native host durably accepts, deduplicates, redacts, and rejects unsupported capture", { skip: process.platform !== "win32" }, async () => {
  const dataDir = await mkdtemp(join(tmpdir(), "fetchpath-browser-host-"));
  const { host, binDir } = await isolatedHost();
  try {
    const probe = { type: "probe", schema_version: 1 };
    assert.equal((await invokeHost(host, probe, dataDir)).accepted, true);
    const check = { ...probe, browser: "Chrome", revision: "0123456789abcdef" };
    const file = join(dataDir, "chrome.probe");
    assert.equal((await invokeHost(host, { ...check, schema_version: 2 }, dataDir)).accepted, false);
    await assert.rejects(readFile(file), { code: "ENOENT" });
    assert.equal((await invokeHost(host, check, dataDir)).accepted, true);
    assert.equal(await readFile(file, "utf8"), check.revision);
    const captureId = randomUUID();
    const request = {
      schema_version: 1,
      type: "capture",
      capture_id: captureId,
      method: "GET",
      url: "https://files.example.test/archive.zip?token=top-secret",
      suggested_filename: "archive.zip",
      referrer: "https://files.example.test/downloads",
      cookies: [{
        name: "session",
        value: "cookie-secret",
        domain: "files.example.test",
        path: "/",
        secure: true,
        hostOnly: true,
        expirationDate: null,
      }],
      user_initiated: true,
    };
    const accepted = await invokeHost(host, request, dataDir);
    const absent = { type: "capture_status", schema_version: 1, capture_id: randomUUID(), resolve_missing: true };
    const returned = await invokeHost(host, absent, dataDir);
    assert.equal(returned.type, "resume");
    assert.equal(returned.capture_id, absent.capture_id);
    assert.equal((await invokeHost(host, { ...request, capture_id: absent.capture_id }, dataDir)).accepted, false);
    const unavailable = await invokeHost(host, { ...request, type: "automatic", capture_id: randomUUID() }, dataDir);
    assert.equal(unavailable.reason, "bridge.engine_unavailable");
    await assert.rejects(readFile(join(dataDir, "browser-inbox", unavailable.capture_id + ".json")), { code: "ENOENT" });
    assert.equal(accepted.accepted, true);
    assert.equal(accepted.deduplicated, false);
    const duplicate = await invokeHost(host, request, dataDir);
    assert.equal(duplicate.accepted, true);
    assert.equal(duplicate.deduplicated, true);

    const publicRecord = await readFile(join(dataDir, "browser-inbox", `${captureId}.json`), "utf8");
    assert.doesNotMatch(publicRecord, /top-secret|cookie-secret|session/);
    const protectedSecret = await readFile(join(dataDir, "browser-secrets", `${captureId}.bin`));
    assert.doesNotMatch(protectedSecret.toString("utf8"), /top-secret|cookie-secret/);

    const rejected = await invokeHost(host, { ...request, capture_id: randomUUID(), method: "POST" }, dataDir);
    assert.equal(rejected.accepted, false);
    assert.equal(rejected.reason, "bridge.unsupported_method");
  } finally {
    await rm(dataDir, { recursive: true, force: true });
    await rm(binDir, { recursive: true, force: true });
  }
});
