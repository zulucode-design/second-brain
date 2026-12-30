// Reading source text for the guard's rules: what is code, what is a test, where a function starts.
// Every mask keeps the length and the line breaks, so an offset means the same in all of them.

const blank = (text) => text.split('\n').map((line) => ' '.repeat(line.length)).join('\n');

const RUST_SKIP = /\/\/[^\n]*|\/\*[\s\S]*?\*\/|(?:\b(?:br|b|r))?(#*)"|'(?:\\u\{[^}]*\}|\\?[^\n])'/g;
const JS_SKIP = /(?<=^|[\s;,({])\/\/[^\n]*|\/\*[\s\S]*?\*\/|<!--[\s\S]*?-->/gm;

/** Rust source with comments, strings and character literals blanked. */
export function maskRust(text) {
  let out = '';
  let from = 0;
  RUST_SKIP.lastIndex = 0;
  for (let match; (match = RUST_SKIP.exec(text)); ) {
    let end = RUST_SKIP.lastIndex;
    if (/^[br#]*"$/.test(match[0])) {
      if (match[0].includes('r')) {
        const close = `"${match[1]}`;
        const found = text.indexOf(close, end);
        end = found < 0 ? text.length : found + close.length;
      } else {
        while (end < text.length && text[end] !== '"') end += text[end] === '\\' ? 2 : 1;
        end += 1;
      }
    }
    out += text.slice(from, match.index) + blank(text.slice(match.index, end));
    from = end;
    RUST_SKIP.lastIndex = end;
  }
  return out + text.slice(from);
}

export const maskScript = (text) => text.replace(JS_SKIP, blank);

/** The offset just past the bracket that closes the one at `open`. */
export function closing(code, open) {
  const pairs = { '(': ')', '{': '}', '[': ']' };
  const [up, down] = [code[open], pairs[code[open]]];
  let depth = 0;
  for (let at = open; at < code.length; at += 1) {
    if (code[at] === up) depth += 1;
    else if (code[at] === down && (depth -= 1) === 0) return at + 1;
  }
  return code.length;
}

// What ends at a `;` or a block. Anything else, such as a field, ends at a comma or with what holds it.
const RUST_ITEM = /^(?:\s|#\[[^\]]*\])*(?:pub|use|mod|fn|impl|struct|enum|trait|type|const|static|unsafe|async|extern|let|thread_local|macro_rules)\b/;

/** The parts of masked Rust that only test builds compile, as [start, end] offsets. */
export function testRanges(code) {
  const ranges = [];
  const attribute = /#\[(?:cfg\((?:all\()?test\b|(?:tokio::)?test\b)/g;
  for (let match; (match = attribute.exec(code)); ) {
    let at = closing(code, match.index + 1);
    const stop = RUST_ITEM.test(code.slice(at, at + 400)) && !/^\s*pub(?:\([^)]*\))?\s+\w+\s*:/.test(code.slice(at, at + 400)) ? /[;{}]/ : /[;{},]/;
    while (at < code.length && !stop.test(code[at])) at = /[([]/.test(code[at]) ? closing(code, at) : at + 1;
    const end = code[at] === '{' ? closing(code, at) : code[at] === '}' ? at : at + 1;
    ranges.push([match.index, end]);
    attribute.lastIndex = end;
  }
  return ranges;
}

const RUST_ROOT = 'src-tauri/src/';
export const isTestFile = (path) => /tests?\.rs$/.test(path);
const parsed = new Map();

/** One Rust file: `code` is what ships and `tests` what only test builds compile, both masked. */
export function rust(path, text) {
  if (parsed.get(text)?.path !== path) {
    const all = maskRust(text);
    let [code, tests, from] = ['', '', 0];
    for (const [start, end] of isTestFile(path) ? [[0, all.length]] : testRanges(all)) {
      code += all.slice(from, start) + blank(all.slice(start, end));
      tests += blank(all.slice(from, start)) + all.slice(start, end);
      from = end;
    }
    parsed.set(text, { path, text, code: code + all.slice(from), tests: tests + blank(all.slice(from)) });
  }
  return parsed.get(text);
}

export function rustFiles(files) {
  return [...files].filter(([path]) => path.startsWith(RUST_ROOT) && path.endsWith('.rs')).map(([path, text]) => rust(path, text));
}

export const lineAt = (text, offset) => text.slice(0, offset).split('\n').length;
export const squeeze = (text) => text.replace(/\s+/g, ' ').trim();

/** The statements of masked code that match, each once, keyed by their text without its layout. `core` is the part that matched. */
export function statementHits(path, text, code, pattern) {
  const hits = [];
  for (const match of code.matchAll(/[^;{}]+[;{}]?/g)) {
    const found = match[0].match(pattern);
    if (!found) continue;
    const start = match.index + match[0].search(/\S/);
    const shown = squeeze(text.slice(start, match.index + match[0].length));
    hits.push({ path, line: lineAt(text, start), key: shown, text: shown, core: squeeze(found[0]) });
  }
  return hits;
}

/** A rule's scan over shipped Rust, one statement at a time. */
export const rustStatements = (pattern, skip = () => false) => (files) =>
  rustFiles(files).filter(({ path }) => !skip(path)).flatMap(({ path, text, code }) => statementHits(path, text, code, pattern));

/** A rule's scan over the app's and the scripts' JavaScript, TypeScript and Svelte. */
export const scriptStatements = (pattern, roots) => (files) =>
  [...files].filter(([path]) => /\.(mjs|js|ts|svelte)$/.test(path) && roots.some((root) => path.startsWith(root)))
    .flatMap(([path, text]) => statementHits(path, text, maskScript(text), pattern));

/** Splits at the commas that are not inside brackets. */
export function splitArguments(text) {
  const parts = [''];
  let depth = 0;
  for (const char of text) {
    if ('([{'.includes(char)) depth += 1;
    if (')]}'.includes(char)) depth -= 1;
    if (char === ',' && depth === 0) parts.push('');
    else parts[parts.length - 1] += char;
  }
  return parts;
}

const functionsOf = new WeakMap();

/** Every shipped function: its name, `impl` type, parameters, return type and body offsets. */
export function rustFunctions(files) {
  if (functionsOf.has(files)) return functionsOf.get(files);
  const functions = [];
  functionsOf.set(files, functions);
  for (const file of rustFiles(files)) {
    const { code } = file;
    const impls = [...code.matchAll(/^[ \t]*(?:unsafe )?(?:impl|trait)\b([^{;]*)\{/gm)].map((match) => ({
      type: match[1].replace(/^\s*<[^{]*?>\s+/, '').replace(/^.*\bfor\s+/s, '').match(/[\w:]+/)?.[0].split('::').at(-1),
      start: match.index,
      end: closing(code, match.index + match[0].length - 1),
    }));
    for (const match of code.matchAll(/\bfn\s+(\w+)/g)) {
      const open = code.indexOf('(', match.index);
      const afterParameters = closing(code, open);
      const bodyAt = afterParameters + code.slice(afterParameters).search(/[{;]/);
      if (code[bodyAt] !== '{') continue;
      const parameters = splitArguments(code.slice(open + 1, afterParameters - 1)).map(squeeze).filter(Boolean);
      functions.push({
        file,
        name: match[1],
        type: impls.findLast(({ start, end }) => start < match.index && match.index < end)?.type,
        start: match.index,
        attributes: code.slice(Math.max(0, match.index - 200), match.index).split(/[;{}]/).at(-1),
        method: /^(?:&\s*(?:'\w+\s+)?)?(?:mut\s+)?self\b/.test(parameters[0] ?? ''),
        parameters,
        returns: squeeze(code.slice(afterParameters, bodyAt)),
        body: bodyAt,
        end: closing(code, bodyAt),
      });
    }
  }
  return functions;
}

const callsOf = new WeakMap();
const CALL = /(\.\s*)?(?:\b(\w+)\s*(?:::\s*<[^()]*?>\s*)?::\s*)?\b([a-z_]\w*)\s*(?:::\s*<[^()]*?>\s*)?\(/g;
const NOT_CALLS = new Set(['if', 'while', 'match', 'for', 'return', 'in', 'fn', 'move', 'loop', 'let', 'else', 'mut', 'ref', 'as']);

/** Finds what a call runs. Functions that share a name are told apart by type, module and file. */
export function callFinder(functions) {
  const named = Map.groupBy(functions, ({ name }) => name);
  const inModule = (path, module) => path.endsWith(`/${module}.rs`) || path.endsWith(`/${module}/mod.rs`);
  const targets = (caller, method, qualifier, name) => {
    const all = named.get(name) ?? [];
    if (method) {
      const own = /\bself\s*$/.test(method) ? all.filter(({ type }) => type && type === caller.type) : [];
      return own.length ? own : all.filter((target) => target.method);
    }
    if (qualifier === 'Self') return all.filter(({ type }) => type === caller.type);
    if (qualifier && /^[A-Z]/.test(qualifier)) return all.filter(({ type }) => type === qualifier);
    const free = all.filter(({ type }) => !type);
    if (qualifier && !['super', 'crate', 'self'].includes(qualifier)) return free.filter(({ file }) => inModule(file.path, qualifier));
    const here = free.filter(({ file }) => file === caller.file);
    return here.length ? here : free;
  };
  return (caller) => {
    if (callsOf.has(caller)) return callsOf.get(caller);
    const { code } = caller.file;
    CALL.lastIndex = caller.body;
    const calls = [];
    callsOf.set(caller, calls);
    for (let match; (match = CALL.exec(code)) && match.index < caller.end; ) {
      const open = CALL.lastIndex - 1;
      const [, dot, qualifier, name] = match;
      if (NOT_CALLS.has(name) || /\bfn\s+$/.test(code.slice(Math.max(0, match.index - 8), match.index))) continue;
      const end = closing(code, open);
      calls.push({
        name,
        start: match.index,
        open,
        end,
        targets: targets(caller, dot && code.slice(Math.max(0, match.index - 40), match.index) + dot.replace('.', ''), qualifier, name),
        arguments: splitArguments(code.slice(open + 1, end - 1)).map(squeeze),
      });
    }
    return calls;
  };
}
