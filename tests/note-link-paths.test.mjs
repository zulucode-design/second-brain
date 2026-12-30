import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { transformWithEsbuild } from 'vite';

const source = await readFile(
  new URL('../src/lib/utils/paths.ts', import.meta.url),
  'utf8'
);
const { code } = await transformWithEsbuild(source, 'paths.ts', {
  loader: 'ts',
  format: 'esm',
  target: 'esnext'
});
const {
  assetSourceToMarkdown,
  assetUrlToLocalPath,
  followFolder,
  followFolderKeys,
  isExternalNotePath,
  movedFolder,
  normalizeLocalAssetPath,
  resolvePathFromFile,
  resolveVaultFilePath,
  withRenamedFile
} = await import(
  `data:text/javascript;base64,${Buffer.from(code).toString('base64')}`
);

test('resolves note links relative to Windows note paths', () => {
  assert.equal(
    resolvePathFromFile('C:\\Vault\\Current.md', './Target.md'),
    'C:/Vault/Target.md'
  );
  assert.equal(
    resolvePathFromFile('C:\\Vault\\Folder\\Current.md', '../Target.md'),
    'C:/Vault/Target.md'
  );
  assert.equal(
    resolvePathFromFile('\\\\server\\share\\Folder\\Current.md', '../Target.md'),
    '//server/share/Target.md'
  );
});

test('preserves Linux relative note-link resolution', () => {
  assert.equal(
    resolvePathFromFile('/vault/folder/Current.md', '../Target.md'),
    '/vault/Target.md'
  );
});

test('converts Windows asset URLs back to portable attachment paths', () => {
  assert.equal(
    normalizeLocalAssetPath('/C:\\Users\\user\\Vault\\image.png'),
    'C:/Users/user/Vault/image.png'
  );
  assert.equal(
    assetSourceToMarkdown(
      'http://asset.localhost/C%3A%5CUsers%5Cuser%5CVault%5C.helixnotes%5Cattachments%5Cimage.png',
      'C:\\Users\\user\\Vault\\Note.md',
      'C:\\Users\\user\\Vault'
    ),
    '.helixnotes/attachments/image.png'
  );
});

test('preserves portable asset paths on Linux and macOS', () => {
  assert.equal(
    assetSourceToMarkdown(
      'asset://localhost/%2Fhome%2Fuser%2FVault%2F.helixnotes%2Fattachments%2Fimage.png',
      '/home/user/Vault/Note.md',
      '/home/user/Vault'
    ),
    '.helixnotes/attachments/image.png'
  );
  assert.equal(
    assetSourceToMarkdown(
      'asset://localhost/%2FUsers%2Fuser%2FVault%2Fassets%2Fimage.png',
      '/Users/user/Vault/notes/Note.md',
      '/Users/user/Vault'
    ),
    '../assets/image.png'
  );
  assert.equal(
    assetSourceToMarkdown('../assets/image.png', '/vault/notes/Note.md', '/vault'),
    '../assets/image.png'
  );
});

test('decodes local asset URLs without damaging platform roots', () => {
  assert.equal(
    assetUrlToLocalPath('http://asset.localhost/C%3A%5CUsers%5Cuser%5CVault%5Cimage.png'),
    'C:/Users/user/Vault/image.png'
  );
  assert.equal(
    assetUrlToLocalPath('asset://localhost/%2Fhome%2Fuser%2FVault%2Fimage.png'),
    '/home/user/Vault/image.png'
  );
  assert.equal(
    assetUrlToLocalPath('http://asset.localhost/%5C%5Cserver%5Cshare%5CVault%5Cimage.png'),
    '//server/share/Vault/image.png'
  );
});

test('resolves vault files consistently across platforms', () => {
  assert.equal(
    resolveVaultFilePath('../assets/image.png', 'C:\\Vault\\notes\\Note.md', 'C:\\Vault'),
    'C:/Vault/assets/image.png'
  );
  assert.equal(
    resolveVaultFilePath('.helixnotes/attachments/image.png', 'C:\\Vault\\notes\\Note.md', 'C:\\Vault'),
    'C:/Vault/.helixnotes/attachments/image.png'
  );
  assert.equal(
    resolveVaultFilePath('../assets/image.png', '/vault/notes/Note.md', '/vault'),
    '/vault/assets/image.png'
  );
  assert.equal(
    resolveVaultFilePath('../assets/image.png', '\\\\server\\share\\Vault\\notes\\Note.md', '\\\\server\\share\\Vault'),
    '//server/share/Vault/assets/image.png'
  );
});

test('a file inside the vault is not treated as external, on either separator', () => {
  assert.equal(isExternalNotePath('/home/u/vault', '/home/u/vault/note.md'), false);
  assert.equal(isExternalNotePath('C:\\vault', 'C:\\vault\\note.md'), false);
  // The stored root and the OS-supplied path need not agree on separator or drive case.
  assert.equal(isExternalNotePath('C:/vault', 'C:\\vault\\sub\\note.md'), false);
  assert.equal(isExternalNotePath('c:\\vault', 'C:\\vault\\note.md'), false);
});

test('a file outside the vault is external, and a sibling prefix is not inside', () => {
  assert.equal(isExternalNotePath('/home/u/vault', '/home/u/elsewhere/note.md'), true);
  assert.equal(isExternalNotePath('C:\\vault', 'D:\\notes\\note.md'), true);
  // `/home/u/vault-archive` starts with the root string but is a different directory.
  assert.equal(isExternalNotePath('/home/u/vault', '/home/u/vault-archive/note.md'), true);
  // No vault open: everything is external.
  assert.equal(isExternalNotePath(null, '/home/u/vault/note.md'), true);
});

test('a renamed note keeps the file name the backend gave it, not its title (#213)', () => {
  // A long title is cut to a shorter file name, and some characters are replaced.
  assert.equal(
    withRenamedFile('Areas/Old.md', '/vault/Areas/' + 'a'.repeat(100) + '.md'),
    'Areas/' + 'a'.repeat(100) + '.md'
  );
  assert.equal(withRenamedFile('Areas/Old.md', 'C:\\Vault\\Areas\\a-b.md'), 'Areas/a-b.md');
  // `$&` in a name is text, not a replacement pattern.
  assert.equal(withRenamedFile('Old.md', '/vault/Price $& tax.md'), 'Price $& tax.md');
});

test('a renamed notebook is followed in what is kept by path, and nothing else is (#307)', () => {
  for (const [from, to, sep] of [
    ['/v/Projects/Kit', '/v/Projects/A longer name', '/'],
    ['C:\\v\\Projects\\Kit', 'C:\\v\\Projects\\Set', '\\']
  ]) {
    assert.equal(followFolder(from, from, to), to);
    assert.equal(followFolder(`${from}${sep}Deep${sep}One.md`, from, to), `${to}${sep}Deep${sep}One.md`);
    // Its name only starts the same.
    assert.equal(followFolder(`${from}chen${sep}One.md`, from, to), `${from}chen${sep}One.md`);
    assert.deepEqual(
      followFolderKeys({ [`${from}${sep}One.md`]: 0, [`${from}.md`]: 1, [from]: 2 }, from, to),
      { [`${to}${sep}One.md`]: 0, [`${from}.md`]: 1, [to]: 2 }
    );
    const deep = `${sep}Deep${sep}One.md`;
    assert.equal(movedFolder(from, from + deep, to + deep), to);
  }
});

test('the sidebar follows a notebook that is renamed as it does one that is moved (#307)', async () => {
  const sidebar = await readFile(new URL('../src/lib/components/Sidebar.svelte', import.meta.url), 'utf8');
  const body = (name) => {
    const start = sidebar.indexOf(`function ${name}(`);
    return start < 0 ? '' : sidebar.slice(start, sidebar.indexOf('\n\t}\n', start));
  };
  const follow = body('followNotebook');
  assert.match(follow, /\$collapsedNotebooks = \$collapsedNotebooks\.map\(p => followFolder\(p, oldPath, newPath\)\)/);
  assert.match(follow, /\$notebookOrder = followFolderKeys\(\$notebookOrder, oldPath, newPath\)/);
  assert.match(follow, /\$noteOrder = followFolderKeys\(\$noteOrder, oldPath, newPath\)/);
  assert.match(follow, /\$activeNotebook\.path\) selectAllNotes\(\)/);

  // After the rename has worked, and before the list is read again.
  const rename = body('handleRename');
  const steps = ['await renameNotebook(', 'followNotebook(nb.path, renamedPath)', 'await refresh()'].map((step) => rename.indexOf(step));
  assert.ok(steps[0] > 0 && steps[1] > steps[0] && steps[2] > steps[1], `steps at ${steps}`);
  assert.match(rename, /movedFolder\(nb\.path, activePath!, newNotePath\)/);
  for (const move of ['nestNotebook', 'handleNotebookReorder']) {
    assert.match(body(move), /followNotebook\(srcPath, \w+\)/);
  }
});
