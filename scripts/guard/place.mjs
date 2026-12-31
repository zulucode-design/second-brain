// Where a hit stands. An old hit excuses one in the new code only when both are the same statement,
// so this tells functions apart, and statements inside one function.
import { implType, mask, squeeze } from './source.mjs';

const ARROW = /(\w+)\s*(?::[^=]*)?[=:]\s*(?:async\s*)?(?:\([^]*\)|\w+)\s*(?::[^=]*)?=>\s*$/;
const METHOD = /^[\s,]*(?:(?:export|default|static|async|get|set|public|private)\s+|\*\s*)*(\w+)\s*\([^]*\)\s*(?::[^=]*)?$/;
const DECLARED = /^\s*(?:(?:export|pub(?:\([^)]*\))?)\s+)?(?:const|let|var|static)\s+(?:mut\s+)?(\w+)/;
const NOT_NAMES = new Set(['if', 'for', 'while', 'switch', 'catch', 'with']);

/** What stands before the brace at `at`: the head of its function, type or block, from its start. */
function headStart(code, at) {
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

/** Whether a script can end a statement at a line break without a semicolon. */
const endsLine = (code, at) => !/[=+\-*/%&|^<>?:,.!~([{]\s*$/.test(code.slice(Math.max(0, at - 200), at)) && !/^\s*[=+\-*/%&|^<>?:,.)\]]/.test(code.slice(at, at + 200));

/** From where to where the statement or argument around an offset goes: to the next `;`, comma, bracket or end of a script's line that is not inside it. */
function partAround(path, code, at) {
  const end = (step, opens, closes) => {
    let depth = 0;
    let to = at;
    for (; to >= 0 && to < code.length; to += step) {
      const char = code[to];
      if (opens.includes(char)) {
        // A brace after the part starts the block that it is the head of.
        if (char === '{' && depth === 0) break;
        depth += 1;
      } else if (closes.includes(char)) {
        if (depth === 0) break;
        depth -= 1;
      } else if (depth === 0 && (';,'.includes(char) || (char === '\n' && !path.endsWith('.rs') && endsLine(code, to)))) break;
      // Before the part, a closing brace ends another one.
      if (step < 0 && char === '}' && depth === 1) break;
    }
    return to;
  };
  return { start: end(-1, ')]}', '([{') + 1, end: end(1, '([{', ')]}') };
}

/** The innermost named block around an offset, its lines, and on which of them the part with the offset is. */
export function placeOf(files, path, at) {
  const text = files.get(path);
  const code = mask(path, text);
  const block = blocksOf(path, text).findLast(({ start, end }) => start < at && at < end);
  // Outside a function a statement is known by what it declares.
  const { name, start, end } = block ?? { name: code.slice(headStart(code, at), at + 200).match(DECLARED)?.[1] ?? '', start: 0, end: text.length };
  const lines = text.slice(start, end).split('\n').map(squeeze);
  const lineOf = (offset) => text.slice(start, offset).split('\n').length - 1;
  const part = partAround(path, code, at);
  const [from, to] = [Math.max(start, part.start), Math.min(end, part.end)];
  // Blank space in front of a part is not of it.
  const first = from + text.slice(from, at).search(/\S|$/);
  return {
    name,
    lines,
    first: lineOf(first),
    last: lineOf(to),
    // What shares a line with the part.
    beside: [text.slice(text.lastIndexOf('\n', first - 1) + 1, first), text.slice(to, `${text}\n`.indexOf('\n', to))].map(squeeze),
    inside: Boolean(block),
  };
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

/**
 * Whether two places hold the same statement: alone between the same two lines, which nobody changed.
 * When something else changed right beside it, that can be the old statement repaired and this a new one.
 * Not seen: a new one exactly where the old one stood, when that was repaired somewhere else.
 */
export function sameSpot(before, after) {
  if (before.beside.some((text, side) => text !== after.beside[side])) return false;
  // A line without a word, such as a closing brace, holds no place.
  const words = ({ lines, first, last }) => lines.map((text, index) => ({ text, index })).filter(({ text, index }) => (index < first || index > last) && /\w/.test(text));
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
  const around = ({ first, last }, all) => [all.findLast(({ index }) => index < first)?.index, all.find(({ index }) => index > last)?.index];
  const [ends, others] = [around(before, old), around(after, now)];
  return ends.every((one, side) => (one === undefined ? others[side] === undefined : kept.some((pair) => pair[0] === one && pair[1] === others[side])));
}
