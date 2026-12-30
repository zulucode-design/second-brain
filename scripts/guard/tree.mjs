// The text of a commit or of the working tree, as a map from path to content.
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const BINARY = /\.(png|ico|icns|gz|zip|jpe?g|gif|webp|onnx|woff2?|ttf|pdf|rpm|exe)$/i;
// Always read whole, because a rule follows calls through them. Other files are read when they change.
const WHOLE = /^(?:src-tauri\/(?:src\/|capabilities\/|[^/]+$)|src\/|scripts\/|tests\/|\.github\/|\.?clippy\.toml$|docs\/agents\/)/;

export function git(args, input, env) {
  const { status, stdout, stderr, error } = spawnSync('git', args, { input, env, maxBuffer: 2 ** 30 });
  if (error || status !== 0) throw new Error(`git ${args.join(' ')} failed: ${error?.message ?? stderr.toString().trim()}`);
  return stdout;
}
const names = (args) => git(args).toString().split('\0').filter(Boolean);
export const commit = (ref) => git(['rev-parse', '--verify', '--quiet', `${ref}^{commit}`]).toString().trim();

function blobs(ref) {
  return new Map(names(['ls-tree', '-r', '-z', '--full-tree', ref]).filter((entry) => entry.includes(' blob '))
    .map((entry) => [entry.slice(entry.indexOf('\t') + 1), entry.split(/[ \t]/)[2]]));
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

// Line endings are dropped, because Git for Windows may check files out with CRLF.
const decode = (bytes) => (bytes.subarray(0, 8000).includes(0) ? '' : bytes.toString('utf8').replace(/\r\n/g, '\n'));

/** The base commit and what is checked: the commit `head`, or HEAD with the working tree on top. */
export function readTrees(base, head) {
  const [old, now] = [blobs(base), blobs(head ?? 'HEAD')];
  const root = git(['rev-parse', '--show-toplevel']).toString().trim();
  const edited = new Map();
  if (!head) {
    for (const path of names(['-C', root, 'diff', '--name-only', '--no-renames', '-z', 'HEAD'])) edited.set(path, null);
    for (const path of names(['-C', root, 'ls-files', '--others', '--exclude-standard', '-z'])) edited.set(path, null);
    for (const path of edited.keys()) {
      now.delete(path);
      if (BINARY.test(path)) continue;
      try {
        edited.set(path, decode(readFileSync(join(root, path))));
      } catch (error) {
        if (!['ENOENT', 'EISDIR'].includes(error.code)) throw error;
      }
    }
  }
  const changed = new Set([...old.keys(), ...now.keys(), ...edited.keys()].filter((path) => old.get(path) !== now.get(path) || edited.has(path)));
  const wanted = (tree) => [...tree].filter(([path]) => !BINARY.test(path) && (WHOLE.test(path) || changed.has(path)));
  const texts = read([...wanted(old), ...wanted(now)].map(([, id]) => id));
  const text = (tree) => new Map(wanted(tree).map(([path, id]) => [path, texts.get(id)]));
  const files = text(now);
  for (const [path, content] of edited) if (content !== null) files.set(path, content);
  return { base: text(old), files, changed: [...changed].sort() };
}
