// Which hits of a rule are new, and which of those the code excuses in writing.
import { readFileSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const own = (path) => fileURLToPath(new URL(`../../${path}`, import.meta.url));
export const SAMPLES = 'tests/fixtures/guard';
const ALLOW = /^\s*(?:\/\/|#|<!--)\s*guard-allow ([\w-]+): (\S.*?)(?:\s*-->)?$/;

export async function loadRules() {
  const names = readdirSync(own('scripts/guard/rules')).filter((name) => name.endsWith('.mjs')).sort();
  return Promise.all(names.map(async (name) => ({ id: name.slice(0, -4), ...(await import(`./rules/${name}`)).default })));
}

/** The samples of a rule, each a small tree. `--- <path>` starts a file and `--- base:<path>` one of the base. */
export function samples(rule) {
  const folder = own(`${SAMPLES}/${rule}`);
  let names = [];
  try {
    names = readdirSync(folder).sort();
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  return names.map((name) => {
    const trees = { files: new Map(), base: new Map() };
    const parts = readFileSync(`${folder}/${name}`, 'utf8').replace(/\r\n/g, '\n').split(/^--- (.+)\n/m);
    for (let index = 1; index < parts.length; index += 2) {
      const [, base, path] = parts[index].match(/^(base:)?(.+)$/);
      trees[base ? 'base' : 'files'].set(path, parts[index + 1]);
    }
    return { name, bad: name.startsWith('bad'), ...trees };
  });
}

const excused = (files, rule, hit) => {
  const lines = (files.get(hit.path) ?? '').split('\n');
  // Something that is gone has no line to stand above, so its exception names it.
  if (hit.name) return lines.map((line) => line.match(ALLOW)).some((match) => match?.[1] === rule && match[2].startsWith(`${hit.name}: `));
  return lines[hit.line - 2]?.match(ALLOW)?.[1] === rule;
};

/**
 * The hits that `files` has and `base` has not. A hit is old when its text stood anywhere in the base,
 * so moved code passes and a copy fails, or when only its details were edited where it stood.
 */
export function newHits(rule, files, base) {
  // A file that did not change has the same hits on both sides. A rule that follows calls between
  // files names what it `reads`, and gets both trees whole.
  const changed = new Set([...files.keys(), ...base.keys()].filter((path) => files.get(path) !== base.get(path)));
  if (rule.reads && ![...changed].some((path) => rule.reads.test(path))) return [];
  if (!rule.reads) [files, base] = [files, base].map((tree) => new Map([...tree].filter(([path]) => changed.has(path))));
  const open = (tree, other) => rule.scan(tree, other).filter((hit) => !excused(tree, rule.id, hit));
  const old = open(base);
  const take = (match) => {
    const at = old.findIndex(match);
    if (at >= 0) old.splice(at, 1);
    return at < 0;
  };
  return open(files, base)
    .filter((hit) => take((before) => before.key === hit.key && before.path === hit.path))
    .filter((hit) => take((before) => before.key === hit.key))
    .filter((hit) => take((before) => hit.core && before.core === hit.core && before.path === hit.path))
    .map(({ path, line, text }) => ({ rule: rule.id, path, line, text }));
}

/** The exceptions `files` has and `base` has not. */
export function newExceptions(files, base) {
  const find = (tree) => [...tree].filter(([path]) => !path.startsWith(SAMPLES)).flatMap(([path, text]) => (text.includes('guard-allow') ? text.split('\n') : []).flatMap((line, index) => {
    const match = line.match(ALLOW);
    return match ? [{ path, line: index + 1, rule: match[1], reason: match[2] }] : [];
  }));
  const old = find(base).map(({ rule, reason }) => `${rule} ${reason}`);
  return find(files).filter(({ rule, reason }) => {
    const at = old.indexOf(`${rule} ${reason}`);
    if (at >= 0) old.splice(at, 1);
    return at < 0;
  });
}
