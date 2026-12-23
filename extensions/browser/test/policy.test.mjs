import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const context = vm.createContext({ URL });
vm.runInContext(readFileSync(new URL("../policy.js", import.meta.url), "utf8"), context);
const policy = context.FetchpathPolicy;

test("Instagram image names follow recognized bytes and keep the original on unknown data", () => {
  for (const [header, suffix] of [
    ["\xff\xd8\xff", "jpg"], ["\x89PNG\r\n\x1a\n", "png"], ["RIFF1234WEBP", "webp"],
    ["GIF89a", "gif"], ["0000ftypavif", "avif"], ["<html>", "png"],
  ]) {
    assert.equal(policy.photoFilename("photo.png", Buffer.from(header, "latin1")), "photo." + suffix);
  }
  assert.equal(policy.photoFilename("photo.jpg", Buffer.from("\x89PNG\r\n\x1a\n", "latin1")), "photo.png");
});

test("social permalinks preserve the publication or slide and discard tracking", () => {
  for (const link of [
    "https://www.instagram.com/p/ABC-12/?img_index=3",
    "https://instagram.com/creator/reel/Q_2/",
    "https://www.facebook.com/photo.php?fbid=123",
    "https://m.facebook.com/story.php?story_fbid=pfbidABC&id=7",
    "https://www.facebook.com/author/posts/123",
    "https://x.com/author/status/123/photo/2",
    "https://twitter.com/author/status/123",
    "https://www.youtube.com/watch?v=video-1",
    "https://youtu.be/video-1",
    "https://www.youtube.com/shorts/video-1",
    "https://www.tiktok.com/@creator/video/1234",
  ]) {
    const url = new URL(link);
    url.searchParams.set("share", "private");
    assert.equal(policy.socialPost(url.href + "#tracking")?.link, link);
  }
  for (const url of ["https://instagram.com/", "https://instagram.com/creator/", "https://www.youtube.com/feed",
    "https://x.com.example.org/a/status/1", "https://user@x.com/a/status/1", "https://facebook.com/photo.php"]) {
    assert.equal(policy.socialPost(url), null);
  }
});

test("post files exclude unrelated hosts, avatars, segmented streams and credentials", () => {
  assert.ok(policy.postFile("X", "image", "https://pbs.twimg.com/media/abc?format=jpg&name=large"));
  assert.ok(policy.postFile("Facebook", "video", "https://video.xx.fbcdn.net/a.mp4?sig=a"));
  assert.equal(policy.postFile("X", "image", "https://pbs.twimg.com/profile_images/a.jpg"), false);
  for (const raw of ["blob:https://instagram.com/id", "https://a.cdninstagram.com/file.m3u8",
    "https://a.cdninstagram.com/file.mp4?bytestart=5", "https://a.cdninstagram.com.evil.test/a.mp4",
    "https://me@a.fbcdn.net/file.mp4", "http://a.fbcdn.net/file.mp4"]) {
    assert.equal(policy.postFile("Instagram", "video", raw), false);
  }
});

test("accepts only HTTP sources and enforces exact-origin exclusions", () => {
  assert.equal(policy.normalizeOrigin("https://files.example.test/a"), "https://files.example.test");
  assert.equal(policy.normalizeOrigin("blob:https://files.example.test/id"), null);
  assert.equal(policy.isExcluded("https://files.example.test/a", ["https://files.example.test"]), true);
  assert.equal(policy.isExcluded("https://cdn.example.test/a", ["https://files.example.test"]), false);
});

test("redaction and filename derivation never expose URL secrets or path separators", () => {
  const raw = "https://user:pass@files.example.test/folder/report%202026.zip?token=secret#private";
  assert.equal(policy.redactUrl(raw), "https://files.example.test/folder/report%202026.zip");
  assert.equal(policy.suggestedFilename(raw), "report 2026.zip");
  assert.equal(policy.suggestedFilename("https://files.example.test/a%2Fb.txt"), "a_b.txt");
  assert.equal(policy.suggestedFilename("https://files.example.test/con.html"), "_con.html");
  assert.equal(policy.pageFilename("https://files.example.test/con.html", "Title"), "_con.html");
  const longSlug = `https://files.example.test/${"a".repeat(300)}.zip`;
  const clipped = policy.suggestedFilename(longSlug);
  assert.ok(Buffer.byteLength(clipped) <= 240, clipped);
  assert.ok(clipped.endsWith(".zip"), clipped);
  assert.doesNotMatch(policy.suggestedFilename("https://files.example.test/a%E2%80%AEb.txt"), /[\u2028-\u202e\u2066-\u2069]/);
  // Truncation that lands on a reserved stem must still stay <= 240 UTF-8 bytes.
  const reservedOverflow = policy.suggestedFilename(`https://files.example.test/conx.${"a".repeat(236)}`);
  assert.ok(Buffer.byteLength(reservedOverflow) <= 240, reservedOverflow);
  assert.doesNotMatch(reservedOverflow.split(".")[0], /^con$/i);
  // Trailing non-ASCII whitespace before a dot must not leave "." or "..".
  assert.equal(policy.suggestedFilename("https://files.example.test/.%C2%A0."), "download.bin");
  assert.equal(policy.suggestedFilename("https://files.example.test/..%C2%A0."), "download.bin");
  // Query format hints supply an extension for extensionless CDN image URLs.
  assert.equal(policy.suggestedFilename("https://pbs.twimg.com/media/abc123?format=jpg&name=large"), "abc123.jpg");
  assert.equal(policy.suggestedFilename("https://images.example.test/photo?fm=webp"), "photo.webp");
  assert.equal(policy.suggestedFilename("https://files.example.test/already.png?format=jpg"), "already.png");
});

test("a page send without a file extension is named from the title, always as a safe .html leaf", () => {
  const profile = "https://www.linkedin.com/in/alcinei-oliveira-42781750/?trk=x";
  assert.equal(policy.pageFilename(profile, "Alcinei Oliveira | LinkedIn"), "Alcinei Oliveira LinkedIn.html");
  assert.equal(policy.pageFilename(profile, ""), "www.linkedin.com-alcinei-oliveira-42781750.html");
  assert.equal(policy.pageFilename("https://grok.com/bot/abc", "  "), "grok.com-abc.html");
  assert.equal(policy.pageFilename("https://example.test/", ""), "example.test.html");
  // Names that already carry an extension are left as the URL gives them.
  assert.equal(policy.pageFilename("https://example.test/a/report.pdf", "Title"), "report.pdf");
  // Unsafe titles stay inside the host's rules: 240 bytes, no reserved names, separators or bidi.
  const unsafe = ["CON", "com1.txt", "..", "a/b\\c‮d<>:\"|?*", "x".repeat(500), "\u{1F600}".repeat(500), "\u0000\u0007"];
  for (const title of unsafe) {
    const name = policy.pageFilename(profile, title);
    assert.ok(Buffer.byteLength(name) <= 240, name);
    assert.match(name, /\.html$/);
    assert.doesNotMatch(name, /[<>:"/\\|?*\u0000-\u001f‪-‮⁦-⁩]/);
    assert.doesNotMatch(name.split(".")[0], /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i);
  }
});

test("filterCookiesForUrl mirrors bridge RFC 6265 scope and caps at 256 cookies", () => {
  const url = "https://sub.example.test/files/2026/report.zip";
  const kept = policy.filterCookiesForUrl(
    [
      { name: "ok_host", value: "1", domain: "sub.example.test", path: "/files", secure: true, hostOnly: true },
      { name: "ok_parent", value: "2", domain: ".example.test", path: "/", secure: false, hostOnly: false },
      { name: "bad_hostonly", value: "3", domain: "example.test", path: "/", secure: true, hostOnly: true },
      { name: "bad_domain", value: "4", domain: "evil.test", path: "/", secure: true, hostOnly: false },
      { name: "bad_path_prefix", value: "5", domain: "sub.example.test", path: "/file", secure: true, hostOnly: true },
      { name: "bad_ctrl", value: "a\nb", domain: "sub.example.test", path: "/", secure: true, hostOnly: true },
    ],
    url,
  );
  assert.deepEqual(
    Array.from(kept, (c) => c.name),
    ["ok_host", "ok_parent"],
  );

  // Secure cookies are dropped for http:// URLs (e.g. localhost).
  const httpKept = policy.filterCookiesForUrl(
    [
      { name: "sec", value: "1", domain: "localhost", path: "/", secure: true, hostOnly: true },
      { name: "plain", value: "2", domain: "localhost", path: "/", secure: false, hostOnly: true },
    ],
    "http://localhost:8080/a",
  );
  assert.deepEqual(
    Array.from(httpKept, (c) => c.name),
    ["plain"],
  );

  // Over 256 cookies are capped to 256, keeping most-specific paths first.
  const many = Array.from({ length: 270 }, (_, i) => ({
    name: `c${i}`,
    value: "v",
    domain: "sub.example.test",
    path: i === 269 ? "/files/2026" : "/",
    secure: true,
    hostOnly: true,
  }));
  const capped = policy.filterCookiesForUrl(many, url);
  assert.equal(capped.length, 256);
  assert.equal(capped[0].name, "c269");

  // UTF-8 byte length (> 4096 bytes) is enforced even when UTF-16 code units <= 4096.
  const multibyteOver = policy.filterCookiesForUrl(
    [{ name: "wide", value: "€".repeat(2000), domain: "sub.example.test", path: "/", secure: true, hostOnly: true }],
    url,
  );
  assert.equal(multibyteOver.length, 0);
});
