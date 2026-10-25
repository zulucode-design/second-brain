import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { deflateRawSync } from 'node:zlib';

const {
  APP_SOURCES, acquireControllerLock, checkProfileRedirects, checkWindowStateRestored, diagnosticLeaks, harnessConfig, journalWindowState, killDue, mutateFixture,
  NOTION_PUBLISHED_TITLES, notionAll, pairedSyncthingConfig, parseOptions, publishedProblems, recoveryOutcome, redactTrace, redirectProfileFolders,
  restoreProfileFolders, restoreProgress, restoreWindowState, snapshotVault, treeHash, zipEntries,
  backupSummary, solidPng, vaultSummary,
} = await import(
  new URL('../scripts/alpha-harness.mjs', import.meta.url)
);

test('walkthrough accepts only a loopback Ollama port', () => {
  assert.equal(parseOptions(['--ollama-port', '11436']).ollamaPort, 11436);
  assert.equal(parseOptions([]).ollamaPort, 11434);
  for (const port of ['0', '70000', '11436.5', 'not-a-port']) {
    assert.throws(() => parseOptions(['--ollama-port', port]), /--ollama-port must be an integer/);
  }
});

test('harness config changes only active vault and backup ownership', () => {
  const original = {
    vaults: [{ path: '/real', name: 'Real', vault_id: 'real-id', notion: { enabled: true } }],
    active_vault: '/real',
    active_bookmark_id: 'bookmark',
    backup_location: '/real-backups',
    backup_max_count: 3,
    theme: 'dark',
    ai_provider: 'ollama',
  };
  const next = harnessConfig(original, '/test/vault', 'test-id', '/test/backups');

  assert.deepEqual(original.vaults[0].notion, { enabled: true }, 'input stays untouched');
  assert.deepEqual(next.vault, { path: '/test/vault', name: 'Alpha Harness', vault_id: 'test-id' });
  assert.equal(next.vaults, undefined);
  assert.equal(next.active_vault, '/test/vault');
  assert.equal(next.active_bookmark_id, undefined);
  assert.equal(next.backup_location, '/test/backups');
  assert.equal(next.backup_max_count, 10);
  assert.equal(next.theme, 'dark');
  assert.equal(next.ai_provider, 'ollama');
});

test('pairing config keeps one explicit peer and a paused disposable vault', () => {
  const peerId = 'AAAAAAA-BBBBBBB-CCCCCCC-DDDDDDD-EEEEEEE-FFFFFFF-GGGGGGG-HHHHHHH';
  const original = { devices: [{ deviceID: 'OLD' }], folders: [{ id: 'old' }], options: { urAccepted: 1 } };
  const next = pairedSyncthingConfig(original, {
    vaultId: 'vault-id',
    vaultPath: 'D:\\SecondBrainTest\\sb88\\runs\\1\\vault',
    peerId,
    peerName: 'Fedora',
    peerIp: '100.64.0.1',
    localIp: '100.64.0.2',
  });

  assert.equal(original.devices[0].deviceID, 'OLD', 'input stays untouched');
  assert.deepEqual(next.devices, [{
    deviceID: peerId,
    name: 'Fedora',
    addresses: ['tcp://100.64.0.1:22000'],
    autoAcceptFolders: false,
  }]);
  assert.equal(next.folders[0].id, 'vault-id');
  assert.equal(next.folders[0].paused, true);
  assert.equal(next.folders[0].type, 'sendonly', 'only a guarded batch lets Syncthing write (#14)');
  assert.equal(next.folders[0].devices[0].deviceID, peerId);
  assert.deepEqual(next.options.listenAddresses, ['tcp://100.64.0.2:22000']);
  for (const key of ['globalAnnounceEnabled', 'localAnnounceEnabled', 'relaysEnabled', 'natEnabled', 'crashReportingEnabled']) {
    assert.equal(next.options[key], false);
  }
  assert.equal(next.options.urAccepted, -1);
});

test('pairing refuses a malformed peer identity', () => {
  assert.throws(
    () => pairedSyncthingConfig({}, {
      vaultId: 'vault-id', vaultPath: '/vault', peerId: 'anything', peerName: 'peer',
      peerIp: '100.64.0.1', localIp: '100.64.0.2',
    }),
    /invalid Syncthing device ID/,
  );
});

test('controller lock excludes a concurrent run and replaces a stale owner', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-lock-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const release = acquireControllerLock(root);
  assert.throws(() => acquireControllerLock(root), /another alpha harness owns/);
  release();

  writeFileSync(
    join(root, 'alpha-harness.lock.json'),
    JSON.stringify({ pid: 2_147_483_647, token: 'stale' }),
  );
  const releaseRecovered = acquireControllerLock(root);
  releaseRecovered();
});

test('Windows launch task targets the logged-in desktop identity', () => {
  const script = readFileSync(new URL('../scripts/windows/alpha-harness.ps1', import.meta.url), 'utf8');
  assert.match(script, /Get-CimInstance Win32_ComputerSystem\)\.UserName/);
  assert.doesNotMatch(script, /USERDOMAIN|USERNAME/);
});

test('public traces drop account names, home paths, and host names', () => {
  const line = JSON.stringify({
    vault: `${homedir()}/sb88/runs/x/fedora/vault`,
    machineLink: 'C:\\Users\\Someone\\AppData\\Local\\io.github.zulucodedesign.SecondBrain\\vaults\\id',
    host: 'DESKTOP-EXAMPLE',
    matching: 5000,
  });
  const redacted = redactTrace(line);
  assert.deepEqual(JSON.parse(redacted), {
    vault: '~/sb88/runs/x/fedora/vault',
    machineLink: '%USERPROFILE%\\AppData\\Local\\io.github.zulucodedesign.SecondBrain\\vaults\\id',
    matching: 5000,
  });
  assert.deepEqual(JSON.parse(redactTrace(JSON.stringify({ matching: 1, host: 'last' }))), { matching: 1 });
});

test('driven gate config turns off scheduled backups and close-to-tray, and nothing else', () => {
  const original = { backup_enabled: true, close_to_tray: true, theme: 'dark', ollama_base_url: 'http://real:11434' };
  assert.equal(harnessConfig(original, '/v', 'id', '/b').backup_enabled, true);
  const next = harnessConfig(original, '/v', 'id', '/b', { driven: true });
  assert.equal(next.backup_enabled, false);
  assert.equal(next.close_to_tray, false);
  assert.equal(next.theme, 'dark');
  assert.equal(next.ollama_base_url, 'http://real:11434');
  assert.equal(harnessConfig(original, '/v', 'id', '/b', { ollamaBaseUrl: 'http://127.0.0.1:11435' }).ollama_base_url, 'http://127.0.0.1:11435');
});

test('snapshot refuses to overwrite existing evidence', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-snapshot-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const vault = join(root, 'vault');
  const snapshot = join(root, 'snapshot');
  mkdirSync(vault);
  mkdirSync(snapshot);
  writeFileSync(join(vault, 'note.md'), 'new');
  writeFileSync(join(snapshot, 'note.md'), 'old');

  assert.throws(() => snapshotVault(vault, snapshot), /snapshot already exists/);
  assert.equal(readFileSync(join(snapshot, 'note.md'), 'utf8'), 'old');
});

test('profile folders are redirected for the run and put back after it', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-profile-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const profile = join(root, 'profile');
  mkdirSync(join(profile, 'logs'), { recursive: true });
  writeFileSync(join(profile, 'logs', 'app.log'), 'the user\'s own log\n');
  const redirects = ['logs', 'EBWebView'].map((name) => ({
    path: join(profile, name), target: join(root, 'run', 'profile', name), aside: join(root, 'aside', name),
  }));
  const link = (target, path) => symlinkSync(target, path, 'junction');

  redirectProfileFolders(redirects, link);
  for (const { path } of redirects) assert.equal(lstatSync(path).isSymbolicLink(), true);
  writeFileSync(join(profile, 'logs', 'app.log'), 'the run\'s log\n');
  mkdirSync(join(profile, 'EBWebView', 'Default'));
  assert.throws(() => redirectProfileFolders(redirects, link), /already redirected/);

  assert.deepEqual(restoreProfileFolders(redirects).map(({ movedBack }) => movedBack), [true, false]);
  assert.equal(readFileSync(join(profile, 'logs', 'app.log'), 'utf8'), 'the user\'s own log\n');
  assert.equal(existsSync(join(profile, 'EBWebView')), false, 'a folder the run created is not left in the profile');
  assert.equal(readFileSync(join(root, 'run', 'profile', 'logs', 'app.log'), 'utf8'), 'the run\'s log\n');
  assert.equal(existsSync(join(root, 'aside')), false);

  restoreProfileFolders(redirects);
  assert.equal(readFileSync(join(profile, 'logs', 'app.log'), 'utf8'), 'the user\'s own log\n', 'restoring twice changes nothing');
  restoreProfileFolders(undefined);
});

test('a profile restore stopped halfway finishes, and never removes a link it did not make', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-profile-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const redirect = { path: join(root, 'logs'), target: join(root, 'run', 'logs'), aside: join(root, 'aside', 'logs') };
  mkdirSync(redirect.aside, { recursive: true });
  writeFileSync(join(redirect.aside, 'app.log'), 'mine');
  // Stopped after the junction went and before the folder came back.
  assert.deepEqual(restoreProfileFolders([redirect]), [{ path: redirect.path, movedBack: true }]);
  assert.equal(readFileSync(join(redirect.path, 'app.log'), 'utf8'), 'mine');

  // Stopped after the folder came back and before its emptied aside directory went.
  mkdirSync(join(root, 'aside'));
  assert.deepEqual(restoreProfileFolders([redirect]), [{ path: redirect.path, movedBack: false }]);
  assert.equal(existsSync(join(root, 'aside')), false);

  rmSync(redirect.path, { recursive: true });
  mkdirSync(join(root, 'elsewhere'));
  symlinkSync(join(root, 'elsewhere'), redirect.path, 'junction');
  assert.throws(() => restoreProfileFolders([redirect]), /not this run's junction/);
  assert.equal(lstatSync(redirect.path).isSymbolicLink(), true);
});

test('a profile the run must not touch is refused before anything changes', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-profile-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, 'users-own-logs'));
  symlinkSync(join(root, 'users-own-logs'), join(root, 'logs'), 'junction');
  const redirect = { path: join(root, 'logs'), target: join(root, 'run', 'logs'), aside: join(root, 'aside', 'logs') };
  assert.throws(() => checkProfileRedirects([redirect]), /already redirected/);
  assert.throws(() => redirectProfileFolders([redirect], () => assert.fail('nothing is linked')), /already redirected/);
  assert.equal(existsSync(join(root, 'run')), false);
  assert.equal(existsSync(join(root, 'aside')), false);
});

test('a folder aside that cannot be read fails the restore instead of passing for absent', (t) => {
  // The denied look needs POSIX permissions: Windows chmod cannot deny it, and root ignores it.
  if (process.platform === 'win32' || process.getuid?.() === 0) return t.skip('needs POSIX permissions as a non-root user');
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-profile-'));
  const asideRoot = join(root, 'aside');
  t.after(() => {
    if (existsSync(asideRoot)) chmodSync(asideRoot, 0o700);
    rmSync(root, { recursive: true, force: true });
  });
  const redirect = { path: join(root, 'logs'), target: join(root, 'run', 'logs'), aside: join(asideRoot, 'logs') };
  mkdirSync(redirect.aside, { recursive: true });
  chmodSync(asideRoot, 0o000);
  assert.throws(() => restoreProfileFolders([redirect]), /EACCES/);
  chmodSync(asideRoot, 0o700);
  assert.deepEqual(restoreProfileFolders([redirect]), [{ path: redirect.path, movedBack: true }]);
  assert.equal(existsSync(asideRoot), false, 'the emptied aside directory is removed');
});

test('every published walkthrough note is checked for omission and duplication', () => {
  assert.equal(NOTION_PUBLISHED_TITLES.length, 5);
  for (const title of NOTION_PUBLISHED_TITLES) {
    const others = NOTION_PUBLISHED_TITLES.filter((other) => other !== title);
    assert.deepEqual(publishedProblems(NOTION_PUBLISHED_TITLES, others), [`not published to Notion: ${title}`]);
    assert.deepEqual(
      publishedProblems(NOTION_PUBLISHED_TITLES, [...NOTION_PUBLISHED_TITLES, title]),
      [`published to Notion more than once: ${title}`],
    );
  }
});

test('a Notion list is read to its last page', async (t) => {
  const seen = [];
  const pages = {
    first: { results: [{ id: 'a' }], has_more: true, next_cursor: 'c2' },
    second: { results: [{ id: 'b' }], has_more: false, next_cursor: null },
  };
  const realFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = realFetch; });
  globalThis.fetch = async (url, options) => {
    seen.push({ url: String(url), body: options.body });
    const later = String(url).includes('start_cursor=c2') || (options.body ?? '').includes('"start_cursor":"c2"');
    return { ok: true, json: async () => (later ? pages.second : pages.first) };
  };

  const children = await notionAll('t', 'GET', '/blocks/p/children?page_size=100');
  const rows = await notionAll('t', 'POST', '/databases/d/query', { page_size: 100 });

  assert.deepEqual(children.map((row) => row.id), ['a', 'b']);
  assert.deepEqual(rows.map((row) => row.id), ['a', 'b']);
  assert.match(seen[1].url, /page_size=100&start_cursor=c2$/);
  assert.equal(JSON.parse(seen[3].body).start_cursor, 'c2');
});

test('each expected note must be in Notion exactly once', () => {
  const titles = ['Walkthrough capture', 'Zettelkasten'];
  assert.deepEqual(publishedProblems(titles, ['Zettelkasten', 'Walkthrough capture', 'Other']), []);
  assert.deepEqual(publishedProblems(titles, ['Zettelkasten']), ['not published to Notion: Walkthrough capture']);
  assert.deepEqual(
    publishedProblems(titles, ['Zettelkasten', 'Walkthrough capture', 'Zettelkasten']),
    ['published to Notion more than once: Zettelkasten'],
  );
});

test('window state is put back as it was, or removed when the run created it', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-window-state-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const live = join(root, '.window-state.json');
  const copy = join(root, 'original-window-state.json');

  writeFileSync(live, '{"main":{"x":10}}');
  const existed = journalWindowState(live, copy);
  writeFileSync(live, '{"main":{"x":-1236}}');
  assert.throws(() => checkWindowStateRestored(existed), /does not match its pre-run hash/);
  restoreWindowState(existed);
  assert.equal(readFileSync(live, 'utf8'), '{"main":{"x":10}}');
  assert.equal(checkWindowStateRestored(existed), existed.originalWindowStateSha256);
  writeFileSync(copy, '{"main":{"x":-1236}}');
  restoreWindowState(existed);
  assert.throws(() => checkWindowStateRestored(existed), /does not match its pre-run hash/, 'a damaged journal copy fails');

  rmSync(live);
  rmSync(copy);
  const absent = journalWindowState(live, copy);
  assert.equal(absent.originalWindowStatePath, null);
  assert.equal(absent.originalWindowStateSha256, null);
  writeFileSync(live, '{"main":{"x":10}}');
  assert.throws(() => checkWindowStateRestored(absent), /did not exist before the run/);
  restoreWindowState(absent);
  assert.equal(checkWindowStateRestored(absent), null);

  restoreWindowState({});
  assert.equal(checkWindowStateRestored({}), null, 'journals from before #167 have nothing to restore or check');
});

// `git diff -- <path>` passes over a path that exists in neither commit, so a stale entry would
// silently drop out of the drift check instead of failing it.
test('every app source the drift check compares exists in the repository', () => {
  assert.ok(APP_SOURCES.length > 0);
  for (const source of APP_SOURCES) {
    assert.ok(existsSync(fileURLToPath(new URL(`../${source}`, import.meta.url))), `APP_SOURCES lists ${source}, which the repository does not have`);
  }
});

test('restore rejects an invalid timeout before touching either machine', () => {
  const result = spawnSync(process.execPath, [
    fileURLToPath(new URL('../scripts/alpha-harness.mjs', import.meta.url)),
    'restore', '--timeout-minutes', 'not-a-number',
  ], { encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /timeout must be a positive number/);
});

test('vault hash covers metadata, empty folders, and names, and nothing else', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-hash-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const vault = join(root, 'vault');
  mkdirSync(join(vault, '.helixnotes'), { recursive: true });
  mkdirSync(join(vault, 'Areas'));
  writeFileSync(join(vault, '.helixnotes', 'vault_id'), 'id');
  writeFileSync(join(vault, 'note.md'), 'body');

  const base = treeHash(vault);
  assert.deepEqual({ files: base.files, directories: base.directories }, { files: 2, directories: 2 });
  assert.equal(treeHash(vault).sha256, base.sha256, 'stable');
  writeFileSync(join(vault, '.helixnotes', 'vault_id'), 'other');
  assert.notEqual(treeHash(vault).sha256, base.sha256, 'metadata content counts');
  writeFileSync(join(vault, '.helixnotes', 'vault_id'), 'id');
  rmSync(join(vault, 'Areas'), { recursive: true });
  assert.notEqual(treeHash(vault).sha256, base.sha256, 'an empty folder counts');
});

test('restore progress reads the journal and stage, and kill points wait for them', (t) => {
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-restore-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const vault = join(root, 'vault');
  mkdirSync(vault);
  assert.deepEqual(restoreProgress(vault), { leftovers: [], phase: null, stagedFiles: 0, rollback: false });
  assert.equal(killDue('journal', restoreProgress(vault), 10), false, 'no restore, no kill');

  writeFileSync(join(root, '.second-brain-restore-journal-1.json'), JSON.stringify({ phase: 'unpacking' }));
  mkdirSync(join(root, '.second-brain-restore-stage-1', 'Areas'), { recursive: true });
  for (let index = 0; index < 5; index += 1) {
    writeFileSync(join(root, '.second-brain-restore-stage-1', 'Areas', `${index}.md`), '');
  }
  const progress = restoreProgress(vault);
  assert.equal(progress.phase, 'unpacking');
  assert.equal(progress.stagedFiles, 5);
  assert.equal(killDue('journal', progress, 10), true);
  assert.equal(killDue('stage-half', progress, 10), true);
  assert.equal(killDue('stage-late', progress, 10), false);
  assert.throws(() => killDue('elsewhere', progress, 10), /unknown kill point/);
});

test('the pre-restore vault differs from the backed-up fixture', async (t) => {
  const { generate, NOTE_COUNT } = await import(new URL('../scripts/sync-fixture.mjs', import.meta.url));
  const root = mkdtempSync(join(tmpdir(), 'alpha-harness-mutate-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, '.helixnotes'));
  writeFileSync(join(root, '.helixnotes', 'vault_id'), 'id');
  generate(root);
  const backedUp = treeHash(root);

  assert.deepEqual(mutateFixture(root), { edited: 500, removed: 500, added: 100 });
  const pre = treeHash(root);
  assert.notEqual(pre.sha256, backedUp.sha256);
  assert.equal(pre.files, backedUp.files - 500 + 100);
  assert.equal(backedUp.files, NOTE_COUNT + 1);
});

test('recovery must land on exactly one whole state', () => {
  assert.equal(recoveryOutcome('a', 'a', 'b'), 'pre-state');
  assert.equal(recoveryOutcome('b', 'a', 'b'), 'post-state');
  assert.equal(recoveryOutcome('c', 'a', 'b'), null);
});

// A minimal archive in the layout the app's exporter writes: local headers, then the directory.
function zipOf(members) {
  const locals = [];
  const directory = [];
  let offset = 0;
  for (const [name, text, method] of members) {
    const data = method === 8 ? deflateRawSync(Buffer.from(text)) : Buffer.from(text);
    const nameBytes = Buffer.from(name);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(method, 8);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt16LE(nameBytes.length, 26);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(method, 10);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt16LE(nameBytes.length, 28);
    central.writeUInt32LE(offset, 42);
    locals.push(local, nameBytes, data);
    directory.push(central, nameBytes);
    offset += local.length + nameBytes.length + data.length;
  }
  const directoryBytes = Buffer.concat(directory);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(members.length, 10);
  end.writeUInt32LE(directoryBytes.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, directoryBytes, end]);
}

test('diagnostic archive members are read back whether stored or deflated', () => {
  const entries = zipEntries(zipOf([['metadata.json', '{"product":"Second Brain"}', 0], ['logs/app.log', 'started\n'.repeat(50), 8]]));
  assert.deepEqual([...entries.keys()], ['metadata.json', 'logs/app.log']);
  assert.equal(entries.get('logs/app.log').toString(), 'started\n'.repeat(50));
  assert.throws(() => zipEntries(Buffer.from('not a zip')), /not a ZIP archive/);
});

test('diagnostic leak check names each planted value and the member that holds it', () => {
  const entries = zipEntries(zipOf([
    ['config.json', '{"openai_api_key":"[redacted]"}', 8],
    ['logs/app.log', 'saved Projects/Walkthrough capture.md', 8],
  ]));
  assert.deepEqual(diagnosticLeaks(entries, { secret: 'sk-planted', path: 'Projects/Walkthrough capture.md' }), [
    { member: 'logs/app.log', planted: 'path' },
  ]);
});

test('diagnostic leak check finds a Windows path escaped in JSON or written with forward slashes', () => {
  const vault = 'D:\\SecondBrainTest\\sb88\\runs\\r1\\windows\\vault';
  const entries = zipEntries(zipOf([
    ['config.json', `{"vaults":[{"path":${JSON.stringify(vault)}}]}`, 8],
    ['logs/app.log', 'opened D:/SecondBrainTest/sb88/runs/r1/windows/vault', 8],
    ['manifest.json', '{"vault":"[redacted]"}', 8],
  ]));
  assert.deepEqual(diagnosticLeaks(entries, { vault }), [
    { member: 'config.json', planted: 'vault' },
    { member: 'logs/app.log', planted: 'vault' },
  ]);
});

test('diagnostic leak check finds a forward-slash path written with backslashes', () => {
  const entries = zipEntries(zipOf([['logs/app.log', 'saved Projects\\Walkthrough capture.md', 8]]));
  assert.deepEqual(diagnosticLeaks(entries, { path: 'Projects/Walkthrough capture.md' }), [
    { member: 'logs/app.log', planted: 'path' },
  ]);
});

test('walkthrough refuses to start without its installer, RPM, or Notion workspace', () => {
  const script = fileURLToPath(new URL('../scripts/alpha-harness.mjs', import.meta.url));
  const env = { ...process.env, SECOND_BRAIN_NOTION_TOKEN: '', SECOND_BRAIN_NOTION_PAGE: '' };
  const noInstaller = spawnSync(process.execPath, [script, 'walkthrough'], { encoding: 'utf8', env });
  assert.equal(noInstaller.status, 1);
  assert.match(noInstaller.stderr, /--windows-installer/);
  const noRpm = spawnSync(process.execPath, [script, 'walkthrough', '--windows-installer', 'D:\\setup.exe'], { encoding: 'utf8', env });
  assert.equal(noRpm.status, 1);
  assert.match(noRpm.stderr, /--fedora-rpm/);
  const noNotion = spawnSync(process.execPath, [
    script, 'walkthrough', '--windows-installer', 'D:\\setup.exe', '--fedora-rpm', 'candidate.rpm',
  ], { encoding: 'utf8', env });
  assert.equal(noNotion.status, 1);
  assert.match(noNotion.stderr, /SECOND_BRAIN_NOTION_TOKEN/);
});

test('acceptance vault summary hashes files, finds markers, and names conflict copies', (t) => {
  const vault = mkdtempSync(join(tmpdir(), 'acceptance-vault-'));
  t.after(() => rmSync(vault, { recursive: true, force: true }));
  mkdirSync(join(vault, 'Areas'));
  mkdirSync(join(vault, '.helixnotes', 'trash'), { recursive: true });
  writeFileSync(join(vault, 'Areas', 'Kept.md'), 'kept zqone');
  writeFileSync(join(vault, 'Areas', 'Kept.sync-conflict-20260101-000000-ABCDEFG.md'), 'copy zqtwo');
  writeFileSync(join(vault, '.helixnotes', 'trash', 'Gone.md'), 'gone zqone');
  writeFileSync(join(vault, '.helixnotes', 'trash', '1_Old.sync-conflict-20260101-000000-ABCDEFG.md'), 'archived');
  const summary = vaultSummary(vault, ['zqone', 'zqtwo', 'zqnone']);
  assert.deepEqual(Object.keys(summary.files).sort(), ['.helixnotes/trash/1_Old.sync-conflict-20260101-000000-ABCDEFG.md', '.helixnotes/trash/Gone.md', 'Areas/Kept.md', 'Areas/Kept.sync-conflict-20260101-000000-ABCDEFG.md']);
  assert.match(summary.files['Areas/Kept.md'], /^[0-9a-f]{64}$/);
  assert.deepEqual(summary.markers, { zqone: ['.helixnotes/trash/Gone.md', 'Areas/Kept.md'], zqtwo: ['Areas/Kept.sync-conflict-20260101-000000-ABCDEFG.md'], zqnone: [] });
  assert.deepEqual(summary.conflicts, ['Areas/Kept.sync-conflict-20260101-000000-ABCDEFG.md']);
});

test('acceptance backup summary reports wanted members by hash and absence', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'acceptance-backup-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const vault = join(directory, 'vault');
  mkdirSync(join(vault, 'Projects'), { recursive: true });
  writeFileSync(join(vault, 'Projects', 'Old.md'), 'old zqold');
  const archive = join(directory, 'backup.zip');
  const zipped = spawnSync('zip', ['-qr', archive, 'Projects'], { cwd: vault });
  if (zipped.error) return t.skip('zip is not installed');
  const { files } = vaultSummary(vault);
  const summary = backupSummary(archive, ['Projects/Old.md', 'Projects/New.md'], ['zqold']);
  assert.deepEqual(summary.wanted, { 'Projects/Old.md': files['Projects/Old.md'], 'Projects/New.md': null });
  assert.deepEqual(summary.markers, { zqold: ['Projects/Old.md'] });
});

test('acceptance images are valid PNGs with their own bytes', () => {
  const red = solidPng(64, 48, [200, 40, 90]);
  const green = solidPng(64, 48, [20, 160, 70]);
  assert.deepEqual([...red.subarray(0, 8)], [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  assert.equal(red.readUInt32BE(16), 64);
  assert.equal(red.readUInt32BE(20), 48);
  assert.notDeepEqual(red, green);
  const file = spawnSync('file', ['-'], { input: red });
  if (!file.error) assert.match(file.stdout.toString(), /PNG image data, 64 x 48, 8-bit\/color RGB/);
});
