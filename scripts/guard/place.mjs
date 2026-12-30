// Where a hit stands. An old hit excuses one in the new code only when both are the same statement,
// so this tells functions apart, and statements inside one function.
import { implType, mask, squeeze } from './source.mjs';

const ARROW = /(\w+)\s*(?::[^=]*)?[=:]\s*(?:async\s*)?(?:\([^]*\)|\w+)\s*(?::[^=]*)?=>\s*$/;
const METHOD = /^[\s,]*(?:(?:export|default|static|async|get|set|public|private)\s+|\*\s*)*(\w+)\s*\([^]*\)\s*(?::[^=]*)?$/;
const DECLARED = /^\s*(?:(?:export|pub(?:\([^)]*\))?)\s+)?(?:const|let|var|static)\s+(?:mut\s+)?(\w+)/;
const NOT_NAMES = new Set(['if', 'for', 'while', 'switch', 'catch', 'with']);

/** What stands before the brace at `at`: the head of its function, type or block, from its start. */
export function headStart(code, at) {
  let depth = 0;
  let from = at;
  for (; from > 0; from -= 1) {
    const char = code[from - 1];
    if (')]'.includes(char)) depth += 1;
    else if ('(['.includes(char) && (depth -= 1) < 0) break;
    else if (depth === 0 && ';{}'.includes(char)) break;
  }
  return from;
}

/** The name that a head gives its block. A test is named by its title. */
function nameOf(path, code, text, from, at) {
  const head = code.slice(from, at);
  if (path.endsWith('.rs')) return head.match(/\bfn\s+(\w+)/)?.[1] ?? implType(head);
  if (/\b(?:test|it|describe)\($/.test(code.slice(Math.max(0, from - 10), from))) return text.slice(from, from + head.search(/,|$/)).trim();
  const name = (head.match(/\b(?:function\b\s*\*?|class)\s*(\w+)/) ?? head.match(ARROW) ?? head.match(METHOD))?.[1];
  return NOT_NAMES.has(name) ? undefined : name;
}

const known = new Map();

/** The named blocks of a file in order. A name holds those around it, so `open < Vault` is not `open < Index`. */
function blocksOf(path, text) {
  if (known.get(text)?.path === path) return known.get(text).blocks;
  const code = mask(path, text);
  const blocks = [];
  const open = [];
  for (const { 0: brace, index } of code.matchAll(/[{}]/g)) {
    if (brace === '{') {
      const own = nameOf(path, code, text, headStart(code, index), index);
      const outer = open.findLast(Boolean);
      const block = own && { name: outer ? `${own} < ${outer.name}` : own, start: index, end: text.length };
      open.push(block);
      if (block) blocks.push(block);
    } else {
      const block = open.pop();
      if (block) block.end = index + 1;
    }
  }
  known.set(text, { path, blocks });
  return blocks;
}

/** The innermost named block around an offset, its lines, and which of them the offset is on. */
export function placeOf(files, path, at) {
  const text = files.get(path);
  const code = mask(path, text);
  const block = blocksOf(path, text).findLast(({ start, end }) => start < at && at < end);
  // Outside a function a statement is known by what it declares.
  const { name, start, end } = block ?? { name: code.slice(headStart(code, at), at + 200).match(DECLARED)?.[1] ?? '', start: 0, end: text.length };
  const lines = text.slice(start, end).split('\n').map(squeeze);
  return { name, lines, line: text.slice(start, at).split('\n').length - 1, inside: Boolean(block) };
}

export const hasBlock = (files, path, name) => files.has(path) && blocksOf(path, files.get(path)).some((block) => block.name === name);

/** Whether two functions are one that got another name: they share half of their lines, as git counts a renamed file. */
export function renamed(before, after) {
  const words = ({ lines }) => lines.filter((text) => /\w/.test(text));
  const [old, now] = [words(before), words(after)];
  const left = [...old];
  const shared = now.filter((text) => {
    const at = left.indexOf(text);
    if (at >= 0) left.splice(at, 1);
    return at >= 0;
  });
  return shared.length * 2 > Math.max(old.length, now.length);
}

/** Whether two places hold the same statement: between the same lines that nobody changed. */
export function sameSpot(before, after) {
  // A line without a word, such as a closing brace, holds no place.
  const words = ({ lines, line }) => lines.map((text, index) => ({ text, index })).filter(({ text, index }) => index === line || /\w/.test(text));
  const [old, now] = [words(before), words(after)];
  let head = 0;
  while (head < old.length && head < now.length && old[head].text === now[head].text) head += 1;
  let tail = 0;
  while (tail < old.length - head && tail < now.length - head && old.at(-1 - tail).text === now.at(-1 - tail).text) tail += 1;
  const [a, b] = [old.slice(head, old.length - tail), now.slice(head, now.length - tail)];
  // The longest common run of lines, as in a diff.
  const common = Array.from({ length: a.length + 1 }, () => new Uint32Array(b.length + 1));
  for (let i = a.length - 1; i >= 0; i -= 1) {
    for (let j = b.length - 1; j >= 0; j -= 1) common[i][j] = a[i].text === b[j].text ? common[i + 1][j + 1] + 1 : Math.max(common[i + 1][j], common[i][j + 1]);
  }
  const kept = [...old.slice(0, head).map(({ index }, at) => [index, now[at].index])];
  for (let i = 0, j = 0; i < a.length && j < b.length; ) {
    if (a[i].text === b[j].text) kept.push([a[i++].index, b[j++].index]);
    else if (common[i + 1][j] >= common[i][j + 1]) i += 1;
    else j += 1;
  }
  for (let at = tail; at > 0; at -= 1) kept.push([old.at(-at).index, now.at(-at).index]);
  return kept.every(([one, other]) => Math.sign(one - before.line) === Math.sign(other - after.line));
}
