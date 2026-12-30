// Reading source text for the guard's rules: what is code, what is a test, where a function starts.
// Every mask keeps the length and the line breaks, so an offset means the same in all of them.

const blank = (text) => text.split('\n').map((line) => ' '.repeat(line.length)).join('\n');

const PAIRS = { ')': '(', ']': '[', '}': '{' };

/** What a mask is made with: a place in the text, and an error for text that no reader of it could follow. */
function reader(path, text) {
  let out = '';
  const self = {
    at: 0,
    keep: (end) => { out += text.slice(self.at, end); self.at = end; },
    hide: (end) => { out += blank(text.slice(self.at, end)); self.at = end; },
    match: (pattern) => { pattern.lastIndex = self.at; return pattern.exec(text)?.[0]; },
    // To go on after a wrong turn would hide code from every rule, so the guard stops instead.
    fail: (what, at = self.at) => { throw new Error(`${path}:${text.slice(0, at).split('\n').length} cannot be read: ${what}`); },
    done: () => out,
  };
  return self;
}

const RUST_RAW = /\b(?:br|cr|r)(#*)"/y;
const RUST_STRING = /(?:\b[bc])?"(?:\\[^]|[^"\\])*"/y;
const RUST_CHAR = /(?:\bb)?'(?:\\u\{[^}]*\}|\\x..|\\.|[\ud800-\udbff][\udc00-\udfff]|[^\\'\n])'/y;
const LIFETIME = /'(?:r#)?[\p{L}_]\w*(?!')/uy;
const WORD = /[\w$\u0080-\uffff]+/y;

/** Rust source with comments, strings and character literals blanked. */
export function maskRust(path, text) {
  const read = reader(path, text);
  const open = [];
  while (read.at < text.length) {
    const char = text[read.at];
    let found;
    if (text.startsWith('//', read.at)) read.hide(read.at + read.match(/[^\n]*/y).length);
    else if (text.startsWith('/*', read.at)) {
      let depth = 0;
      let end = read.at;
      do {
        const mark = text.slice(end).match(/\/\*|\*\//);
        if (!mark) read.fail('a comment does not end');
        depth += mark[0] === '/*' ? 1 : -1;
        end += mark.index + 2;
      } while (depth);
      read.hide(end);
    } else if ((found = read.match(RUST_RAW))) {
      const end = text.indexOf(`"${found.replace(/[^#]/g, '')}`, read.at + found.length);
      if (end < 0) read.fail('a string does not end');
      read.hide(end + found.replace(/[^#]/g, '').length + 1);
    } else if ((found = read.match(RUST_STRING) ?? read.match(RUST_CHAR))) read.hide(read.at + found.length);
    else if (char === '"') read.fail('a string does not end');
    else if ((found = read.match(LIFETIME) ?? read.match(WORD))) read.keep(read.at + found.length);
    else if (char === "'") read.fail('a quote starts neither a character nor a lifetime');
    else {
      if ('([{'.includes(char)) open.push(read.at);
      else if (PAIRS[char] && text[open.pop()] !== PAIRS[char]) read.fail(`${char} closes nothing`);
      read.keep(read.at + 1);
    }
  }
  if (open.length) read.fail(`${text[open.at(-1)]} is never closed`, open.at(-1));
  return read.done();
}

// What a slash means is taken only from the one token before it, and only where that token settles it.
// After these a value is due, so a slash starts a regular expression.
const BEFORE_VALUE = new Set(['return', 'typeof', 'case', 'in', 'delete', 'void', 'throw', 'new', 'instanceof', 'default', 'else', 'do']);
const OPERATOR = /[=([{,;:!&|?+\-*%~^</]/;
const HAS_CONDITION = new Set(['if', 'while', 'for', 'with']);
// After any other word it divides, but these can also be a name, stand before a type or end a statement.
const UNSETTLED = new Set(['await', 'yield', 'of', 'break', 'continue', 'debugger', 'as', 'satisfies', 'is', 'keyof', 'infer', 'asserts', 'readonly', 'unique',
  'catch', 'class', 'const', 'enum', 'export', 'extends', 'finally', 'for', 'function', 'if', 'import', 'switch', 'try', 'var', 'while', 'with']);
const REGEX = /\/(?:\\.|\[(?:\\.|[^\]\\\n])*\]|[^/\\[\n])+\//y;
const QUOTED = /'(?:\\[^]|[^'\\\n])*'|"(?:\\[^]|[^"\\\n])*"/y;
const NUMBER = /\d[\w.]*/y;
const MARKUP = /<!--[^]*?(?:-->|$(?![^]))|<style\b[^]*?(?:<\/style>|$(?![^]))|<script\b[^>]*>|\{(?:[#:@]\w+(?:\s+if\b)?|\/(?:if|each|await|key|snippet)(?=\s*\}))?/g;

/**
 * JavaScript, TypeScript or Svelte with comments, the inside of strings, templates and regular
 * expressions, and Svelte's markup blanked. Quotes stay, so a text still counts as an argument.
 */
export function maskScript(path, text) {
  const read = reader(path, text);
  const { keep, hide, match, fail } = read;
  const odd = text.search(/[\r\u2028\u2029]/);
  if (odd >= 0) fail('a line end other than a line feed; write it as an escape', odd);

  const template = () => {
    const start = read.at;
    keep(start + 1);
    for (let end = start + 1; ; ) {
      if (end >= text.length) fail('a template does not end', start);
      if (text[end] === '`') {
        hide(end);
        return keep(end + 1);
      }
      if (text.startsWith('${', end)) {
        hide(end);
        keep(end + 2);
        code('}');
        keep(read.at + 1);
        end = read.at;
      } else end += text[end] === '\\' ? 2 : 1;
    }
  };

  /** Reads code up to `end`: the brace that closes the one before it, a closing tag, or the end of the file. */
  const code = (end) => {
    const start = read.at;
    const open = [];
    let word = '';
    // Whether the last token ended a value: true, false, or undefined where that token does not tell.
    let value = false;
    let mark = '';
    let line = false;
    while (read.at < text.length) {
      const { at } = read;
      const char = text[at];
      let found;
      if (/\s/.test(char)) { line ||= char === '\n'; keep(at + 1); continue; }
      if ((found = match(/\/\/[^\n]*|\/\*[^]*?\*\//y))) { line ||= found.includes('\n'); hide(at + found.length); continue; }
      if (text.startsWith('/*', at)) fail('a comment does not end');
      if (end && !open.length && text.startsWith(end, at)) return;
      if (end === '</script' && text.startsWith(end, at)) break;
      const member = mark === '.' || mark === '#';
      // A type or a statement without a semicolon may end with its line, and then the slash starts anew.
      if (line && value) value = undefined;
      line = false;
      if (char === '/' && value === undefined) {
        if (match(REGEX)) fail('cannot tell a regex from a division here; put brackets round it');
        value = true;
      }
      const last = word;
      word = '';
      if (char === "'" || char === '"' || (char === '/' && !value)) {
        found = match(char === '/' ? REGEX : QUOTED) ?? fail(`${char === '/' ? 'a regular expression' : 'a string'} does not end on its line`);
        keep(at + 1);
        hide(at + found.length - 1);
        keep(at + found.length);
        value = true;
      } else if (char === '`') {
        template();
        value = true;
      } else if ((found = match(NUMBER))) {
        keep(at + found.length);
        value = true;
      } else if ((found = match(WORD))) {
        keep(at + found.length);
        word = member ? '' : found;
        value = BEFORE_VALUE.has(word) ? false : UNSETTLED.has(word) ? undefined : true;
        // `for await (` has a condition as `for (` has.
        if (last === 'for' && word === 'await') word = 'for';
      } else {
        if ('([{'.includes(char)) open.push({ at, char, condition: HAS_CONDITION.has(last) });
        if (PAIRS[char]) {
          const opened = open.pop();
          if (opened?.char !== PAIRS[char]) fail(`${char} closes nothing`);
          // A brace may end a block or a value.
          value = char === '}' ? undefined : !opened.condition;
        } else if ((found = match(/\+\+|--|=>|\.\.\./y))) {
          value = /[+-]/.test(found) ? undefined : false;
          mark = found;
          keep(at + found.length);
          continue;
        } else if (char === '!' && value !== false && text[at + 1] !== '=') value = undefined;
        else value = OPERATOR.test(char) ? false : undefined;
        keep(at + 1);
      }
      mark = char;
    }
    if (open.length) fail(`${open.at(-1).char} is never closed`, open.at(-1).at);
    if (end && !text.startsWith(end, read.at)) fail('the code does not end', start);
  };

  if (!path.endsWith('.svelte')) {
    if (text.startsWith('#!')) hide(match(/[^\n]*/y).length);
    code();
    return read.done();
  }
  for (let found; (MARKUP.lastIndex = read.at, found = MARKUP.exec(text)); ) {
    const [mark] = found;
    hide(found.index);
    if (/^<!--(?![^]*-->$)|^<style(?![^]*<\/style>$)/.test(mark)) fail('the markup does not end');
    if (mark[0] === '{') keep(read.at + 1);
    hide(found.index + mark.length);
    if (mark.startsWith('<script')) code('</script');
    if (mark[0] === '{') {
      code('}');
      keep(read.at + 1);
    }
  }
  hide(text.length);
  return read.done();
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

// Only the file itself proves that no user gets it, not its name or a `mod` line in some other file.
const TEST_FILE = /^\s*(?:#!\[[^\]]*\]\s*)*?#!\[cfg\(test\)\]/;
export const isScript = (path) => /\.(?:[cm]?[jt]s|svelte)$/.test(path);
const parsed = new Map();

/** One Rust file: `code` is what ships and `tests` what only test builds compile, both masked. */
export function rust(path, text) {
  if (parsed.get(text)?.path !== path) {
    const all = maskRust(path, text);
    let [code, tests, from] = ['', '', 0];
    for (const [start, end] of TEST_FILE.test(all) ? [[0, all.length]] : testRanges(all)) {
      code += all.slice(from, start) + blank(all.slice(start, end));
      tests += blank(all.slice(from, start)) + all.slice(start, end);
      from = end;
    }
    parsed.set(text, { path, text, all, code: code + all.slice(from), tests: tests + blank(all.slice(from)) });
  }
  return parsed.get(text);
}

/** Every Rust file but the app's build script, which runs on no user's machine. */
export function rustFiles(files) {
  return [...files].filter(([path]) => path.endsWith('.rs') && path !== 'src-tauri/build.rs').map(([path, text]) => rust(path, text));
}

export const lineAt = (text, offset) => text.slice(0, offset).split('\n').length;
export const squeeze = (text) => text.replace(/\s+/g, ' ').trim();

/** The statements of masked code that match, each once, keyed by their text without its layout. */
export function statementHits(path, text, code, pattern) {
  const hits = [];
  for (const match of code.matchAll(/[^;{}]+[;{}]?/g)) {
    // Neither a line break nor a space inside a call changes what it is.
    if (!pattern.test(squeeze(match[0]).replace(/ ?(::|\.) ?| (?=\()/g, '$1'))) continue;
    const start = match.index + match[0].search(/\S/);
    const shown = squeeze(text.slice(start, match.index + match[0].length));
    hits.push({ path, line: lineAt(text, start), at: start, key: shown, text: shown, core: '' });
  }
  return hits;
}

/** A rule's scan over shipped Rust, one statement at a time. */
export const rustStatements = (pattern, skip = () => false) => (files) =>
  rustFiles(files).filter(({ path }) => !skip(path)).flatMap(({ path, text, code }) => statementHits(path, text, code, pattern));

/** A rule's scan over every JavaScript, TypeScript and Svelte file that is not a report's evidence. */
export const scriptStatements = (pattern) => (files) =>
  [...files].filter(([path]) => isScript(path) && !path.startsWith('docs/'))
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
      let open = match.index + match[0].length;
      // The bounds of a type parameter may hold brackets and arrows of their own.
      for (let depth = 0; open < code.length && (depth || code[open] !== '('); open += 1) depth += code[open] === '<' ? 1 : code[open] === '>' && !/[-=]/.test(code[open - 1]) ? -1 : 0;
      const afterParameters = closing(code, open);
      let bodyAt = afterParameters;
      while (bodyAt < code.length && !/[{;]/.test(code[bodyAt])) bodyAt = /[([]/.test(code[bodyAt]) ? closing(code, bodyAt) : bodyAt + 1;
      if (code[bodyAt] !== '{') continue;
      let head = match.index;
      while (head > 0 && !/[;{}]/.test(code[head - 1])) head -= 1;
      const parameters = splitArguments(code.slice(open + 1, afterParameters - 1)).map(squeeze).filter(Boolean);
      functions.push({
        file,
        name: match[1],
        type: impls.findLast(({ start, end }) => start < match.index && match.index < end)?.type,
        start: match.index,
        attributes: code.slice(head, match.index),
        async: /\basync\s+(?:unsafe\s+)?$/.test(code.slice(head, match.index)) || /\bFuture\b/.test(code.slice(afterParameters, bodyAt)),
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
    qualifier = imports(caller.file).find(({ local }) => local === qualifier)?.name ?? qualifier;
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
    if (qualifier && !['super', 'crate', 'self'].includes(qualifier)) {
      const there = free.filter(({ file }) => inModule(file.path, qualifier));
      // A module written inside its file has no file of its own.
      return there.length ? there : free.filter(({ file }) => file === caller.file);
    }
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
