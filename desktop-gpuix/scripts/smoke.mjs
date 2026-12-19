// SPDX-FileCopyrightText: 2026 Deltamod Community contributors
// SPDX-License-Identifier: EUPL-1.2
import { launch } from '@gpuix/react/automation';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';

const output = path.resolve(process.argv[2] || 'smoke-results');
if (fs.existsSync(output)) throw new Error('Choose a new screenshot evidence directory.');
fs.mkdirSync(output, { recursive: true });
const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-gpuix-smoke-'));
const source = path.join(temporary, 'source');
const resources = path.join(temporary, 'resources');
const repository = path.resolve(import.meta.dirname, '../..');
// Release hosts require an explicit third-party root even for this read-only
// smoke. Build a disposable, symlink-free resource tree from repository-owned
// inputs instead of weakening that packaged-runtime requirement.
fs.mkdirSync(path.join(resources, 'third-party'), { recursive: true });
fs.cpSync(path.join(repository, 'games'), path.join(resources, 'games'), { recursive: true });
fs.mkdirSync(path.join(resources, 'web'), { recursive: true });
fs.cpSync(path.join(repository, 'web', 'themes'), path.join(resources, 'web', 'themes'), { recursive: true });
function fixtureFile(relative, value) {
  const file = path.join(source, relative);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify(value) + '\n');
}
function sourceDigest() {
  const hash = createHash('sha256');
  function visit(directory, prefix = '') {
    for (const name of fs.readdirSync(directory).sort()) {
      const file = path.join(directory, name);
      const relative = `${prefix}${name}`;
      const stat = fs.lstatSync(file);
      if (stat.isSymbolicLink()) throw new Error('Smoke fixture contains an unexpected link.');
      hash.update(relative + '\0');
      if (stat.isDirectory()) { hash.update('directory\0'); visit(file, `${relative}/`); }
      else if (stat.isFile()) { hash.update(String(stat.size) + '\0'); hash.update(fs.readFileSync(file)); }
      else throw new Error('Unexpected fixture entry.');
    }
  }
  visit(source);
  return hash.digest('hex');
}
let app;
const captureScreenshots = process.env.GPUIX_SMOKE_SCREENSHOTS === '1';
const screenshot = async filename => {
  if (captureScreenshots) await app.screenshot({ path: path.join(output, filename) });
};
try {
  fixtureFile('profiles/installations.json', {
    current_index: 0, installations: [{ index: 0, name: 'Deltarune fixture' }, { index: 1, name: 'Undertale fixture' }],
  });
  fixtureFile('deltamod_system-0/store.json', { gamePid: 'toby.deltarune', gamePath: '' });
  fixtureFile('deltamod_system-1/store.json', { gamePid: 'toby.undertale', gamePath: '' });
  fixtureFile('mods/fixture-mod/manifest.json', { uid: 'fixture-mod', name: 'Enabled fixture mod' });
  fixtureFile('runtime/mods-state.json', { enabled: ['fixture-mod'] });
  fixtureFile('packets/legacy-fixture/__deltaID.json', { uniqueId: 'legacy-fixture', name: 'Unknown-state fixture mod' });
  const before = sourceDigest();
  const entry = fileURLToPath(new URL('../dist/main.js', import.meta.url));
   app = await launch({ command: process.execPath, args: [entry, '--resources-root', resources, '--state-root', path.join(temporary, 'state'),
    '--source-profile', source, '--no-focus', '--reduce-motion', '--opaque'] });
  await app.getByTestId('home-ready').waitFor();
  // Keep provider networking until last: native safety/navigation checks must
  // not depend on GameBanana availability or wait behind a provider request.
  for (const route of ['home', 'library', 'settings', 'installations', 'credits']) {
    await app.getByTestId(`nav-${route}`).click();
    await screenshot(`${route}.png`);
  }
  await app.getByTestId('nav-installations').click();
  await app.getByTestId('select-installation-1').click();
  await app.getByTestId('preview-selected-1').waitFor();
   await screenshot('preview-selection.png');
  await app.getByTestId('nav-library').click();
  await app.getByTestId('library-status-enabled').click();
  await app.getByTestId('library-mod-fixture-mod').waitFor();
   await screenshot('enabled-library.png');
  await app.getByTestId('library-status-unknown').click();
   await app.getByTestId('library-mod-legacy-fixture').waitFor();
   await screenshot('unknown-state-library.png');
  await app.getByTestId('nav-settings').click();
  await app.getByTestId('detach-profile').waitFor();
  const settingsTree = (await app.call('getTree', {})).tree;
  const settingsNodes = [];
  const collectSettingsNodes = node => { if (node.type === 'div' || node.type === 'virtual-list') settingsNodes.push(node); for (const child of node.children || []) collectSettingsNodes(child); };
  collectSettingsNodes(settingsTree);
  const scrollable = (await Promise.all(settingsNodes.map(async node => ({ node, result: await app.call('getScrollOffset', { elementId: node.id }) }))))
    .filter(item => item.result.offset && item.node.bounds?.width > 500)
    .sort((a, b) => (b.node.bounds?.height || 0) - (a.node.bounds?.height || 0))[0]?.node;
  if (scrollable) await app.call('scrollTo', { elementId: scrollable.id, x: 0, y: 9999 });
    await app.getByTestId('detach-profile').click();
    await app.getByTestId('confirm-detach-profile').waitFor();
    if (process.env.GPUIX_SMOKE_DEBUG === '1') {
      const tree = (await app.call('getTree', {})).tree;
      const found = [];
      const visit = node => { if (node.testId || node.text === 'Disconnect profile') found.push({ testId: node.testId, text: node.text, props: node.props, bounds: node.bounds }); for (const child of node.children || []) visit(child); };
      visit(tree);
      console.error('detach tree', JSON.stringify(found, null, 2));
    }
    await app.getByTestId('confirm-detach-profile').click();
    if (process.env.GPUIX_SMOKE_DEBUG === '1') {
      await new Promise(resolve => setTimeout(resolve, 500));
      const tree = (await app.call('getTree', {})).tree;
      const found = [];
      const visit = node => { if (node.testId || node.text === 'Disconnect profile' || node.text === 'Profile attached' || node.text === 'No profile attached') found.push({ testId: node.testId, text: node.text, bounds: node.bounds }); for (const child of node.children || []) visit(child); };
      visit(tree);
      console.error('after detach tree', JSON.stringify(found, null, 2));
    }
  await app.getByTestId('profile-detached-state').waitFor();
  await app.getByTestId('nav-library').click();
  await app.getByTestId('profile-detached').waitFor();
  await screenshot('disconnected-profile.png');
  const after = sourceDigest();
  if (after !== before) throw new Error('Read-only preview changed the source fixture.');
  fs.writeFileSync(path.join(output, 'profile-safety.json'), JSON.stringify({
    schemaVersion: 1, sourceUnchanged: true, beforeSha256: before, afterSha256: after,
     checks: ['native-window-automation', 'session-only-installation-selection', 'enabled-and-unknown-library-filters', 'profile-disconnect'],
     screenshotSupport: captureScreenshots,
   }, null, 2) + '\n', { flag: 'wx' });
   await app.getByTestId('nav-shop').click();
   await screenshot('shop.png');
  // Actual GPUI screenshots and fixture safety, not provider uptime, real video,
  // patching, account login, trusted packaging or full migration parity.
} finally {
  try { if (app) await app.close(); }
  finally { fs.rmSync(temporary, { recursive: true, force: true, maxRetries: 3 }); }
}
