// Reading source text for the guard's rules: what is code, what is a test, where a function starts.
// Every mask keeps the length and the line breaks, so an offset means the same in all of them.

const blank = (text) => text.split('\n').map((line) => ' '.repeat(line.length)).join('\n');

const RUST_SKIP = /\/\/[^\n]*|\/\*[\s\S]*?\*\/|(?:\b(?:br|b|r))?(#*)"|'(?:\\u\{[^}]*\}|\\?[^\n])'/g;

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

// A slash after one of these starts a regular expression, and after anything else it divides.
const BEFORE_REGEX = /(?:^|[(,=:[!&|?{}<>;*%~^]|(?<!\+)\+|(?<!-)-|\b(?:return|typeof|case|in|of|delete|void|throw|new|else|do|await|yield))$/;
const REGEX = /\/(?:\\.|\[(?:\\.|[^\]\\\n])*\]|[^/\\[\n])+\//y;
const QUOTED = /'(?:\\[^]|[^'\\\n])*'?|"(?:\\[^]|[^"\\\n])*"?/y;
const SCRIPT_COMMENT = /\/\/[^\n]*|\/\*[^]*?(?:\*\/|$)/y;
const MARKUP = /<!--[^]*?-->|<style\b[^]*?<\/style>|<script\b[^>]*>|\{(?:[#/:@]\w*)?/g;

/**
 * JavaScript, TypeScript or Svelte with comments, the inside of strings, templates and regular
 * expressions, and Svelte's markup blanked. Quotes stay, so a text still counts as an argument.
 */
export function maskScript(path, text) {
  let at = text.startsWith('#!') ? text.indexOf('\n') : 0;
  let out = ' '.repeat(at);
  const keep = (end) => { out += text.slice(at, end); at = end; };
  const hide = (end) => { out += blank(text.slice(at, end)); at = end; };
  const match = (pattern) => { pattern.lastIndex = at; return pattern.exec(text)?.[0].length ?? 0; };

  const template = () => {
    keep(at + 1);
    let end = at;
    while (end < text.length && text[end] !== '`') {
      if (text.startsWith('${', end)) {
        hide(end);
        keep(end + 2);
        code();
        keep(at + 1);
        end = at;
      } else end += text[end] === '\\' ? 2 : 1;
    }
    hide(end);
    keep(at + 1);
  };
  /** Reads code up to the brace that closes the one before it, or to the end of its script. */
  const code = () => {
    let depth = 0;
    // The end of the last code before a slash, which tells what the slash is.
    let before = at;
    for (let length; at < text.length && !text.startsWith('</script', at); ) {
      const char = text[at];
      if (/\s/.test(char)) { keep(at + 1); continue; }
      if (char === '/' && (length = match(SCRIPT_COMMENT))) { hide(at + length); continue; }
      if (char === '}' && (depth -= 1) < 0) return;
      if (char === '{') depth += 1;
      const inside = /['"]/.test(char) ? match(QUOTED) : char === '/' && BEFORE_REGEX.test(text.slice(Math.max(0, before - 12), before)) ? match(REGEX) : 0;
      if (char === '`') template();
      else if (inside > 1) {
        keep(at + 1);
        hide(at + inside - 2);
        keep(at + 1);
      } else keep(at + 1);
      before = at;
    }
  };

  if (!path.endsWith('.svelte')) {
    // A brace too many ends one round, and the rest is still code.
    while (at < text.length) { code(); keep(at + 1); }
    return out;
  }
  for (let found; (MARKUP.lastIndex = at, found = MARKUP.exec(text)); ) {
    const [mark] = found;
    hide(found.index);
    if (mark[0] === '{') keep(at + 1);
    hide(found.index + mark.length);
    if (mark[0] === '{' || mark.startsWith('<script')) {
      code();
      if (mark[0] === '{') keep(at + 1);
    }
  }
  hide(text.length);
  return out;
}

const masks = new Map();

/** The file with everything that is not code blanked. */
export function mask(path, text) {
  if (path.endsWith('.rs')) return rust(path, text).all;
  const key = `${path.endsWith('.svelte')}${text}`;
  if (!masks.has(key)) masks.set(key, maskScript(path, text));
  return masks.get(key);
}

/** What clippy.toml bans. A path in a comment is not banned. */
export const bannedPaths = (files) => [...files].filter(([path]) => /(?:^|\/)\.?clippy\.toml$/.test(path))
  .flatMap(([, text]) => [...text.replace(/("[^"\n]*")|#[^\n]*/g, '$1').matchAll(/"((?:\w+::)+\w+)"/g)].map((match) => match[1]));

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

/** The parts of masked Rust that only test builds compile, as [start, end] offsets. */
function testRanges(code) {
  const ranges = [];
  const attribute = /(?:#\[[^\]]*\]\s*)*?#\[(?:cfg\((?:all\()?test\b|(?:tokio::)?test\b)/g;
  const item = /^(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|extern|default)\s+)*(?:const|static|fn|mod|use|impl|struct|enum|trait|type|let|thread_local|macro_rules)\b/;
  for (let match; (match = attribute.exec(code)); ) {
    let at = match.index;
    for (; code[at] === '#'; at += code.slice(at).search(/\S|$/)) at = closing(code, at + 1);
    // A field, an argument or a match arm ends at its comma, or with the braces around it.
    const ends = item.test(code.slice(at, at + 80)) ? /[;{]/ : /[;{},)]/;
    while (at < code.length && !ends.test(code[at])) at = /[([]/.test(code[at]) ? closing(code, at) : at + 1;
    const end = code[at] === '{' ? closing(code, at) : /[})]/.test(code[at]) ? at : at + 1;
    ranges.push([match.index, end]);
    attribute.lastIndex = end;
  }
  return ranges;
}

const RUST_ROOT = 'src-tauri/src/';
const isTestFile = (path) => /(?:^|[/_])tests?\.rs$/.test(path);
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
    parsed.set(text, { path, text, all, code: code + all.slice(from), tests: tests + blank(all.slice(from)) });
  }
  return parsed.get(text);
}

export function rustFiles(files) {
  return [...files].filter(([path]) => path.startsWith(RUST_ROOT) && path.endsWith('.rs')).map(([path, text]) => rust(path, text));
}

export const lineAt = (text, offset) => text.slice(0, offset).split('\n').length;
export const squeeze = (text) => text.replace(/\s+/g, ' ').trim();

/** The statements of masked code that match, each once, keyed by their text without its layout. */
export function statementHits(path, text, code, pattern) {
  const hits = [];
  for (const match of code.matchAll(/[^;{}]+[;{}]?/g)) {
    if (!pattern.test(match[0])) continue;
    const start = match.index + match[0].search(/\S/);
    const shown = squeeze(text.slice(start, match.index + match[0].length));
    hits.push({ path, line: lineAt(text, start), at: start, key: shown, text: shown, core: '' });
  }
  return hits;
}

/** A rule's scan over shipped Rust, one statement at a time. */
export const rustStatements = (pattern, skip = () => false) => (files) =>
  rustFiles(files).filter(({ path }) => !skip(path)).flatMap(({ path, text, code }) => statementHits(path, text, code, pattern));

/** A rule's scan over the app's and the scripts' JavaScript, TypeScript and Svelte. */
export const scriptStatements = (pattern, roots) => (files) =>
  [...files].filter(([path]) => /\.(?:[cm]?[jt]s|svelte)$/.test(path) && roots.some((root) => path.startsWith(root)))
    .flatMap(([path, text]) => statementHits(path, text, mask(path, text), pattern));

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

/** The type an `impl` or a `trait` is for, from the text before its brace. */
export const implType = (head) => head.match(/^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(?:impl|trait)\b([^]*)$/)?.[1]
  .replace(/^\s*<[^{]*?>\s+/, '').replace(/^.*\bfor\s+/s, '').match(/[\w:]+/)?.[0].split('::').at(-1);

const functionsOf = new WeakMap();

/** Every shipped function: its name, `impl` type, parameters, return type and body offsets. */
export function rustFunctions(files) {
  if (functionsOf.has(files)) return functionsOf.get(files);
  const functions = [];
  functionsOf.set(files, functions);
  for (const file of rustFiles(files)) {
    const { code } = file;
    const impls = [...code.matchAll(/^[ \t]*(?:pub(?:\([^)]*\))? )?(?:unsafe )?(?:impl|trait)\b[^{;]*\{/gm)].map((match) => ({
      type: implType(match[0].slice(0, -1)),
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

const importsOf = new WeakMap();

/** What the file's `use` lines bring in: the local name, the name where it comes from, and the modules on the way. */
function imports(file) {
  if (!importsOf.has(file)) {
    importsOf.set(file, [...file.code.matchAll(/^[ \t]*(?:pub(?:\([^)]*\))? )?use\s([^;]*);/gm)].flatMap(([, use]) => {
      const modules = [...use.matchAll(/\b\w+(?=\s*::)/g)].map(([module]) => module);
      return [...use.matchAll(/\b(\w+)\b(?!\s*::)(?:\s+as\s+(\w+))?/g)].map(([, name, local]) => ({ local: local ?? name, name, modules }));
    }));
  }
  return importsOf.get(file);
}

const callsOf = new WeakMap();
const CALL = /(\.\s*)?(?:\b(\w+)\s*(?:::\s*<[^()]*?>\s*)?::\s*)?\b([a-z_]\w*)\s*(?:::\s*<[^()]*?>\s*)?\(/g;
const NOT_CALLS = new Set(['if', 'while', 'match', 'for', 'return', 'in', 'fn', 'move', 'loop', 'let', 'else', 'mut', 'ref', 'as']);

/** Finds what a call runs. Functions that share a name are told apart by type, module and file. */
export function callFinder(functions) {
  const named = Map.groupBy(functions, ({ name }) => name);
  const inModule = (path, module) => path.endsWith(`/${module}.rs`) || path.endsWith(`/${module}/mod.rs`);
  const targets = (caller, method, qualifier, called) => {
    const uses = method || qualifier ? [] : imports(caller.file).filter(({ local }) => local === called);
    const name = uses[0]?.name ?? called;
    const all = named.get(name) ?? [];
    // Two files may each have a type of this name. The caller's own file comes first.
    const near = (some) => {
      const here = some.filter(({ file }) => file === caller.file);
      return here.length ? here : some;
    };
    if (method) {
      const own = /\bself\s*$/.test(method) ? all.filter(({ type }) => type && type === caller.type) : [];
      return own.length ? near(own) : all.filter((target) => target.method);
    }
    if (qualifier === 'Self') return near(all.filter(({ type }) => type === caller.type));
    if (qualifier && /^[A-Z]/.test(qualifier)) return near(all.filter(({ type }) => type === qualifier));
    const free = all.filter(({ type }) => !type);
    if (qualifier && !['super', 'crate', 'self'].includes(qualifier)) return free.filter(({ file }) => inModule(file.path, qualifier));
    const imported = free.filter(({ file }) => uses.some(({ modules }) => modules.some((module) => inModule(file.path, module))));
    return imported.length ? imported : near(free);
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
