// Which tests are known to run on some system, so that the list of known mistakes may rest on them.
// This names the shapes it accepts. A test in any other shape counts as not running.
//
// What it cannot see: a test that returns early, or whose checks prove nothing.
import { headStart } from './place.mjs';
import { closing, mask, rustFiles, splitArguments } from './source.mjs';

/** The parts between the commas of `code` from one offset to another, each as [start, end]. */
function partsOf(code, start, end) {
  let at = start;
  return splitArguments(code.slice(start, end)).map((part) => {
    const from = at + Math.max(0, part.search(/\S/));
    at += part.length + 1;
    return [from, from + part.trim().length];
  }).filter(([from, to]) => to > from);
}

/** Whether an expression asks which system this is, itself or through a constant that does. */
function platformTest(code) {
  const constants = [...code.matchAll(/\bconst\s+(\w+)\s*=([^;]*);/g)].filter(([, , value]) => !/=>|\bfunction\b/.test(value));
  const names = new Set();
  const asks = (expression) => /\bprocess\.platform\b/.test(expression) || [...expression.matchAll(/(?<![\w$.])[\w$]+/g)].some(([name]) => names.has(name));
  for (let size = -1; size !== names.size; ) {
    size = names.size;
    for (const [, name, value] of constants) if (asks(value)) names.add(name);
  }
  return asks;
}

function scriptTests(path, text) {
  const code = mask(path, text);
  const asks = platformTest(code);
  const underPlatform = (at) => asks(code.slice(0, at).match(/\bif\s*\(([^{};]*)\)\s*\{?\s*(?:return\s+)?\w+\.$/)?.[1] ?? '');
  const skips = [...code.matchAll(/\b(?:skip|todo)\b/g)].map(({ index }) => index).filter((at) => !underPlatform(at));

  // `key: value`, or `key` alone for a constant of that name. Anything else, such as a spread, may hide a skip.
  const mayRun = ([from, to]) => code[from] === '{' && partsOf(code, from + 1, to - 1).every(([start, end]) => {
    const [found, , key] = text.slice(start, end).match(/^(['"]?)(\w+)\1\s*(?::|$)/) ?? [];
    if (!found || key === 'todo') return false;
    return key !== 'skip' || asks(found.endsWith(':') ? code.slice(start + found.length, end) : key);
  });
  const calls = [...code.matchAll(/\b(test|it|describe|suite)\s*\(/g)].map((match) => {
    const open = match.index + match[0].length - 1;
    const end = closing(code, open);
    const parts = partsOf(code, open + 1, end - 1);
    const [first, ...rest] = parts;
    const [from, to] = parts.at(-1) ?? [0, 0];
    const callback = code.slice(from, to).match(/^(?:async\s+)?(?:function\s*\w*\s*\(([^()]*)\)\s*|(?:\(([^()]*)\)|(\w+))\s*=>)/);
    const name = first && text.slice(...first).match(/^(['"`])([^]*)\1$/)?.[2];
    const context = (callback?.[1] ?? callback?.[2] ?? callback?.[3] ?? '').trim();
    const body = code.slice(from + (callback?.[0].length ?? 0), to);
    // The context may go to a helper, unless one in this file skips.
    const handsOn = /^\w+$/.test(context) && new RegExp(`(?<![\\w$.])${context}\\b(?!\\s*\\.\\s*\\w)`).test(body);
    return { kind: match[1], start: match.index, end, from, to, name, handsOn, computed: context && new RegExp(`(?<![\\w$.])${context}\\s*(?:\\?\\.\\s*)?\\[`).test(body), sound: Boolean(name && callback && (rest.length === 1 || (rest.length === 2 && mayRun(rest[0])))) };
  });
  const leaks = skips.some((at) => !calls.some(({ start, end }) => start < at && at < end));

  /** Whether the call is a statement of its own, in blocks that are sure to run. */
  const reached = ({ start }) => {
    let depth = 0;
    const before = code.slice(0, start).replace(/(?:\bawait\s+)?(?:\b\w+\.)?$/, '').trimEnd();
    if (before && !/[;{}]$/.test(before) && !/^for\b/.test(before.slice(headStart(code, before.length)).trim())) return false;
    for (let at = start - 1; at >= 0; at -= 1) {
      if (code[at] === '}') depth += 1;
      if (code[at] !== '{' || (depth -= 1) >= 0) continue;
      depth = 0;
      const from = headStart(code, at);
      const head = code.slice(from, at).trim();
      const around = calls.findLast((call) => call.from <= at && at < call.to && !code.slice(call.from, at).includes('{'));
      const loop = /^for\b/.test(head) || (/=>$/.test(head) && /\.forEach\($/.test(code.slice(0, from)));
      const system = /^if\s*\(/.test(head) && asks(head);
      if (!loop && !system && !around?.sound) return false;
    }
    return true;
  };
  return calls.filter((call) => call.kind === 'test' && call.sound && !call.computed && !(call.handsOn && leaks)
    && !skips.some((at) => call.from <= at && at < call.to) && reached(call)).map(({ name }) => name);
}

// `cfg(...)` may only ask for a system or for a test build. `cfg(any())` asks for nothing.
const SYSTEM = /\b(?:unix|windows|target_os|target_family|target_arch)\b/;
const onlyAsks = (condition, wanted) => wanted.test(condition) && /^(?:\s|[(),=]|\b(?:unix|windows|target_os|target_family|target_arch|test|any|all|not)\b)*$/.test(condition);
const accepted = (attribute) => {
  const [, name, rest = ''] = attribute.match(/^#!?\[\s*([\w:]+)([^]*)\]$/) ?? [];
  if (name === 'cfg') return onlyAsks(rest, /\btest\b|\b(?:unix|windows|target_\w+)\b/);
  if (name === 'cfg_attr') return onlyAsks(splitArguments(rest.trim().slice(1, -1))[0], SYSTEM);
  return ['test', 'tokio::test', 'should_panic', 'allow', 'expect'].includes(name);
};

function rustTests({ all, tests: code }) {
  const attributesOf = (list) => list.match(/#!?\[[^\]]*\]/g) ?? [];
  if (!attributesOf(all).filter((attribute) => /^#!\[\s*cfg/.test(attribute)).every(accepted)) return [];
  const items = [...code.matchAll(/((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(fn|mod)\s+(\w+)/g)].map((match) => ({
    attributes: attributesOf(match[1]), kind: match[2], name: match[3], start: match.index, end: closing(code, code.indexOf('{', match.index)),
  }));
  const shut = items.filter(({ kind, attributes }) => kind === 'mod' && !attributes.every(accepted));
  return items.filter(({ kind, attributes, start }) => kind === 'fn' && attributes.some((attribute) => /^#\[(?:tokio::)?test\b/.test(attribute)) && attributes.every(accepted)
    && !shut.some((outer) => outer.start < start && start < outer.end)).map(({ name }) => name);
}

/** The names of the tests that are known to run. */
export const runningTests = (files) => new Set([
  ...[...files].filter(([path]) => /^tests\/[^/]*\.test\.mjs$/.test(path)).flatMap(([path, text]) => scriptTests(path, text))
    // `${platform}: it holds` runs once per platform, so its fixed part is the name to cite.
    .flatMap((name) => name.replace(/\\(.)/g, '$1').split(/\$\{[^}]*\}/).map((part) => part.replace(/^[:\s]+/, ''))),
  ...rustFiles(files).flatMap(rustTests),
]);
