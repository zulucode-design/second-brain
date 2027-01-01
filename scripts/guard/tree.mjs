// The text of a commit or of the working tree, as a map from path to content.
import { spawnSync } from 'node:child_process';
import { lstatSync, readFileSync, readlinkSync } from 'node:fs';
import { join } from 'node:path';

// Left unread, because their bytes are packed: what stands in a picture or in its metadata is for review.
const BINARY = /\.(png|ico|icns|gz|zip|jpe?g|gif|webp|onnx|woff2?|ttf|pdf|rpm|exe)$/i;
// Always read whole, because a rule follows calls through them. Other files are read when they change.
const WHOLE = /^(?:src-tauri\/(?:src\/|capabilities\/|[^/]+$)|src\/|scripts\/|tests\/|\.github\/|\.?clippy\.toml$|docs\/agents\/|.*\.rs$)/;

export function git(args, input, env) {
  const { status, stdout, stderr, error } = spawnSync('git', args, { input, env, maxBuffer: 2 ** 30 });
  if (error || status !== 0) throw new Error(`git ${args.join(' ')} failed: ${error?.message ?? stderr.toString().trim()}`);
  return stdout;
}
const names = (args) => {
  const list = git(args).toString();
  // A name in another encoding would match no file, and the file would go unread.
  if (list.includes('\uFFFD')) throw new Error(`a file name is not UTF-8: ${list.split('\0').find((name) => name.includes('\uFFFD'))}`);
  return list.split('\0').filter(Boolean);
};
export const commit = (ref) => git(['rev-parse', '--verify', '--quiet', `${ref}^{commit}`]).toString().trim();

// A link hides what it stands for, so only a report's evidence may hold one.
const MAY_LINK = /^docs\//;
const LINK = 'is a link or a repository of its own, so what it holds cannot be checked';

function blobs(ref) {
  const entries = names(['ls-tree', '-r', '-z', '--full-tree', ref]).map((entry) => {
    const [mode, , id] = entry.split(/[ \t]/);
    return { mode, id, path: entry.slice(entry.indexOf('\t') + 1) };
  });
  const link = entries.find(({ mode, path }) => !mode.startsWith('100') && !MAY_LINK.test(path));
  if (link) throw new Error(`${link.path} ${LINK}`);
  return new Map(entries.filter(({ mode }) => mode !== '160000').map(({ id, path }) => [path, id]));
}

function read(ids) {
  const texts = new Map();
  const wanted = [...new Set(ids)];
  if (!wanted.length) return texts;
  const all = git(['cat-file', '--batch'], wanted.join('\n') + '\n');
  let at = 0;
  for (const id of wanted) {
    const line = all.indexOf(10, at);
    const size = Number(all.subarray(at, line).toString().split(' ')[2]);
    if (!Number.isInteger(size)) throw new Error(`git could not read ${id}`);
    texts.set(id, decode(all.subarray(line + 1, line + 1 + size)));
    at = line + size + 2;
  }
  return texts;
}

// Git for Windows may check files out with CRLF. PowerShell writes UTF-16, which without its zeros
// reads as text; that also shows what a binary file holds in the clear.
const decode = (bytes) => bytes.toString('utf8').replace(/\0/g, '').replace(/^\uFEFF/, '').replace(/\r\n/g, '\n');

/** The base commit and what is checked: the commit or tree `head`, or HEAD with the working tree on top. */
export function readTrees(base, head) {
  const [old, now] = [blobs(base), blobs(head ?? 'HEAD')];
  const root = git(['rev-parse', '--show-toplevel']).toString().trim();
  const edited = new Map();
  if (!head) {
    for (const path of names(['-C', root, 'diff', '--name-only', '--no-renames', '-z', 'HEAD'])) edited.set(path, null);
    for (const path of names(['-C', root, 'ls-files', '--others', '--exclude-standard', '-z'])) edited.set(path, null);
    for (const path of edited.keys()) {
      now.delete(path);
      const entry = lstatSync(join(root, path), { throwIfNoEntry: false });
      if (entry && !entry.isFile() && !MAY_LINK.test(path)) throw new Error(`${path} ${LINK}`);
      if (BINARY.test(path)) continue;
      // A commit holds the path a link leads to.
      if (entry?.isSymbolicLink()) edited.set(path, readlinkSync(join(root, path)));
      else if (entry?.isFile()) edited.set(path, decode(readFileSync(join(root, path))));
    }
  }
  const changed = new Set([...old.keys(), ...now.keys(), ...edited.keys()].filter((path) => old.get(path) !== now.get(path) || edited.has(path)));
  const wanted = (tree) => [...tree].filter(([path]) => !BINARY.test(path) && (WHOLE.test(path) || changed.has(path)));
  const texts = read([...wanted(old), ...wanted(now)].map(([, id]) => id));
  const text = (tree) => new Map(wanted(tree).map(([path, id]) => [path, texts.get(id)]));
  const files = text(now);
  for (const [path, content] of edited) if (content !== null) files.set(path, content);
  return { base: text(old), files, changed: [...changed].sort(), paths: [...new Set([...now.keys(), ...files.keys()])] };
}
