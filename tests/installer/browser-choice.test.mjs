// Setup may guide the person to the extension; the browser must load it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';

const hooks = readFileSync(new URL('../../apps/desktop/src-tauri/installer-hooks.nsh', import.meta.url), 'utf8');
const post = hooks.match(/!macro NSIS_HOOK_POSTINSTALL\b([\s\S]*?)!macroend/)?.[1];

test('desktop updates ship every Chromium asset under the same unpacked directory', () => {
  const config = JSON.parse(readFileSync(new URL('../../apps/desktop/src-tauri/tauri.conf.json', import.meta.url)));
  const resources = config.bundle.resources;
  const base = new URL('../../extensions/browser/', import.meta.url);
  const assets = readdirSync(base).filter((name) => /\.(js|html|css)$/.test(name));
  assets.push(...readdirSync(new URL('icons/', base)).map((name) => 'icons/' + name));
  for (const asset of assets) {
    assert.equal(resources['../../../extensions/browser/' + asset], 'browser-extension/' + asset);
  }
  assert.equal(resources['binaries/manifest.chromium.json'], 'browser-extension/manifest.json');
});

test('desktop uses the guided finish page and only headless installs offer the folder fallback', () => {
  assert.ok(post);
  const installer = readFileSync(new URL('../../apps/desktop/src-tauri/installer.nsi', import.meta.url), 'utf8');
  assert.match(installer, /Function RunMainBinary[\s\S]*?\$FpConnectBrowser = 1[\s\S]*?"--connect-browser"/);
  assert.match(post, /\$\{SecBrowser\}\s+\$\{AndIfNot\} \$\{SectionIsSelected\} \$\{SecDesktop\}\s+MessageBox/);
  assert.match(post, /MessageBox MB_YESNO\|MB_ICONQUESTION\|MB_DEFBUTTON2 "Show how to add the optional Fetchpath browser extension/);
  assert.match(post, /browser will ask you to load it/);
  assert.match(post, /IDNO fetchpath_browser_done\s+ExecShell "open" "\$INSTDIR\\browser-extension"/);
  assert.match(post, /chrome:\/\/extensions.*edge:\/\/extensions.*Developer mode.*Load unpacked/);
  assert.match(post, /toolbar button to check the connection/);
  assert.doesNotMatch(post, /--install-extension|ExtensionInstallForcelist/);
});

test('silent and passive setup bypass both optional choices', () => {
  assert.ok(post);
  const interactive = post.indexOf('${IfNot} ${Silent}');
  const passive = post.indexOf('${AndIf} $PassiveMode != 1', interactive);
  const browser = post.indexOf('Show how to add the optional Fetchpath browser extension', passive);
  const end = post.lastIndexOf('${EndIf}');
  assert.ok(interactive >= 0 && passive > interactive && browser > passive && end > browser);
});
