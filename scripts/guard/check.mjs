// Which hits of a rule are new, and which of those the code excuses in writing.
import { readFileSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { hasBlock, placeOf, renamed, sameSpot } from './place.mjs';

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
 * The hits that `files` has and `base` has not. An old hit excuses one new one: the same words in the
 * same function, also when it moved to another file or got another name, or the same statement edited
 * where it stood with nothing else changed beside it. The same words in another function are new.
 */
export function newHits(rule, files, base) {
  // A file that did not change has the same hits on both sides. A rule that follows calls between
  // files names what it `reads`, and gets both trees whole.
  const changed = new Set([...files.keys(), ...base.keys()].filter((path) => files.get(path) !== base.get(path)));
  if (rule.reads && ![...changed].some((path) => rule.reads.test(path))) return [];
  if (!rule.reads) [files, base] = [files, base].map((tree) => new Map([...tree].filter(([path]) => changed.has(path))));
  const open = (tree, other) => rule.scan(tree, other).filter((hit) => !excused(tree, rule.id, hit)).map((hit) => {
    let place;
    // Only a hit that needs it is placed. One without an offset, such as an address, is known by its words.
    return { ...hit, place: () => (place ??= hit.at === undefined ? { name: '' } : placeOf(tree, hit.path, hit.at)) };
  });
  const old = open(base);
  const unmatched = (same) => (hit) => {
    const at = old.findIndex((before) => same(before, hit));
    if (at >= 0) old.splice(at, 1);
    return at < 0;
  };
  const inPlace = (a, b) => a.path === b.path && a.place().name === b.place().name;
  // A function moved or got another name only when it is gone from where it was, and was not there before.
  const gone = (a, b) => !hasBlock(files, a.path, a.place().name) && !hasBlock(base, b.path, b.place().name);
  const moved = (a, b) => a.at === undefined || (a.place().name !== '' && a.place().name === b.place().name && gone(a, b));
  const again = (a, b) => a.path === b.path && a.place().inside && b.place().inside && gone(a, b) && renamed(a.place(), b.place());
  return open(files, base)
    .filter(unmatched((a, b) => a.key === b.key && inPlace(a, b)))
    .filter(unmatched((a, b) => a.key === b.key && (moved(a, b) || again(a, b))))
    .filter(unmatched((a, b) => a.core !== undefined && a.core === b.core && inPlace(a, b) && sameSpot(a.place(), b.place())))
    .map(({ path, line, text }) => ({ rule: rule.id, path, line, text }));
}

/** The exceptions `files` has and `base` has not. One that now stands above another line is new. */
export function newExceptions(files, base) {
  const find = (tree) => [...tree].filter(([path]) => !path.startsWith(SAMPLES)).flatMap(([path, text]) => (text.includes('guard-allow') ? text.split('\n') : []).flatMap((line, index, lines) => {
    const match = line.match(ALLOW);
    if (!match) return [];
    const [, rule, reason] = match;
    return [{ known: [path, rule, reason, lines[index + 1]?.trim()].join('\n'), path, line: index + 1, rule, reason }];
  }));
  const old = find(base).map(({ known }) => known);
  return find(files).filter(({ known }) => {
    const at = old.indexOf(known);
    if (at >= 0) old.splice(at, 1);
    return at < 0;
  }).map(({ known, ...exception }) => exception);
}
