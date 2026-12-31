// Reading source text for the guard's rules: what is code, what is a test, where a function starts.
// A mask keeps the length and the line breaks, so an offset means the same in all of them. Rules match on
// the canonical text made from it, and `from` leads an offset there back to the file.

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

/** Rust source with comments and the inside of strings and character literals blanked. Quotes stay. */
export function maskRust(path, text) {
  const read = reader(path, text);
  const literal = (start, end) => { read.hide(start); read.keep(start + 1); read.hide(end); read.keep(end + 1); };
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
      literal(read.at + found.length - 1, end);
      read.hide(end + found.replace(/[^#]/g, '').length + 1);
    } else if ((found = read.match(RUST_STRING) ?? read.match(RUST_CHAR))) literal(read.at + found.search(/["']/), read.at + found.length - 1);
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

const TOKEN = /[\w$\u0080-\uffff]+|\S/g;
const WORDS = /[\w$\u0080-\uffff]{2}/;
// A bracket after one of these holds a value and calls nothing.
const BEFORE_GROUP = /^(?:[=([{,;:?&|<+\-*/%^~]|return|else|in|if|while|match|await|yield|throw|typeof|case)$/;
const canonicals = new Map();

/**
 * Masked code in the one form that rules match on. Left out is what changes no meaning: space other than one
 * between two words, a comma before a closing bracket, brackets around a single value, `mut` on a binding, the
 * type arguments of a call (`::<T>`), and the question mark of `?.`.
 */
export function canonical(masked, isRust, path = '') {
  const known = `${isRust}${masked}`;
  if (canonicals.has(known)) return canonicals.get(known);
  const tokens = [...masked.matchAll(TOKEN)].map(({ 0: text, index }) => ({ text, at: index, gone: false }));
  const text = (index) => tokens[index]?.text ?? '';
  const open = [];
  if (isRust) tokens.forEach(({ at: start }, i) => {
    if (text(i) + text(i + 1) + text(i + 2) !== '::<') return;
    const uncertain = () => { throw new Error(`${path}:${lineAt(masked, start)} cannot be read: no clear end of the type arguments in \`${masked.slice(start, start + 60)}\``); };
    // A value stands only in `{...}` or after the `;` of `[T; N]`. There `<` and `>` compare or shift.
    const pastValue = (at) => {
      for (let depth = 0; depth >= 0; ) {
        if ((at += 1) >= tokens.length) uncertain();
        depth += /^[([{]$/.test(text(at)) ? 1 : /^[)\]}]$/.test(text(at)) ? -1 : 0;
      }
      return at;
    };
    const around = [];
    let end = i + 2;
    do {
      const one = text(end);
      if (one === '{' || (one === ';' && around.at(-1) === '[')) end = pastValue(end);
      if (/^[<([]$/.test(one)) around.push(one);
      // The arrow of a function type closes nothing.
      else if (one === ';' || /^[)\]]$/.test(one) || (one === '>' && text(end - 1) !== '-')) {
        if (around.pop() !== { ';': '[', ')': '(', ']': '[', '>': '<' }[one]) uncertain();
      } else if (!one || one === '}') uncertain();
      end += 1;
    } while (around.length);
    for (let at = i; at < end; at += 1) tokens[at].gone = true;
  });
  tokens.forEach((token, i) => {
    if (token.gone) return;
    if (token.text === ',') {
      if (/^[)\]}]$/.test(text(i + 1))) token.gone = true;
      else if (open.length) open.at(-1).list = true;
    } else if (token.text === 'mut' && isRust) token.gone = !/^[&*]$/.test(text(i - 1)) && text(i - 2) !== "'";
    else if (token.text === '?' && !isRust && masked[token.at + 1] === '.' && !/^\d/.test(text(i + 2))) {
      token.gone = true;
      if (/^[([]$/.test(text(i + 2))) tokens[i + 1].gone = true;
    } else if (/^[([{]$/.test(token.text)) {
      const group = token.text === '(' && (!i || BEFORE_GROUP.test(text(i - 1)) || text(i - 2) + text(i - 1) === '=>');
      open.push({ token, group, empty: /^[)]$/.test(text(i + 1)) });
    } else if (/^[)\]}]$/.test(token.text)) {
      const { token: start, group, empty, list } = open.pop() ?? {};
      // In JavaScript the condition of an `if` needs its brackets, but no rule reads it.
      if (group && !empty && !list && text(i + 1) !== '(') start.gone = token.gone = true;
    }
  });
  let [code, last] = ['', ''];
  const from = [];
  for (const { text: word, at } of tokens.filter(({ gone }) => !gone)) {
    if (WORDS.test(last + word[0])) { code += ' '; from.push(at - 1); }
    code += word;
    last = word.at(-1);
    for (let i = 0; i < word.length; i += 1) from.push(at + i);
  }
  from.push(masked.length);
  canonicals.set(known, { code, from });
  return canonicals.get(known);
}

/** What one `use` brings in: each name as this file writes it, with its whole path. */
function imported(tree, path = []) {
  return splitArguments(tree).flatMap((part) => {
    const [, before, inner, name, local] = part.match(/^((?:\w*::)*)(?:\{([^]*)\}|(\w+)(?: as (\w+))?)$/) ?? [];
    if (before === undefined) return [];
    const whole = [...path, ...before.split('::').filter(Boolean)];
    if (inner !== undefined) return imported(inner, whole);
    if (name !== 'self') whole.push(name);
    return [{ local: local ?? whole.at(-1), path: whole.join('::') }];
  });
}

/** Where a `use` holds: from the brace around `at` to its end, as offsets of the file. */
function scopeOf({ code, from }, at) {
  let [start, depth] = [at, 0];
  while (start > 0 && depth >= 0) {
    start -= 1;
    depth += code[start] === '}' ? 1 : code[start] === '{' ? -1 : 0;
  }
  return depth < 0 ? [from[start], from[closing(code, start) - 1]] : [0, Infinity];
}

/** Canonical Rust in which a call through an imported name shows its whole path, as `std::fs::write(` for `write(`. */
function withPaths(path, text, { code, from }, seen) {
  const uses = Map.groupBy([...seen.code.matchAll(/(?<=^|[;{}\])]|\bpub )use\b ?([^;]*);/g)].flatMap(({ 1: tree, index }) => { const scope = scopeOf(seen, index); return imported(tree).map((one) => ({ ...one, scope })); }), ({ local }) => local);
  let out = '';
  const back = [];
  let done = 0;
  const copy = (end) => { out += code.slice(done, end); while (done < end) back.push(from[done++]); };
  for (const { 0: word, index } of code.matchAll(/(?<![\w.$]|::|\bfn )\w+(?=::|\(|=Default::default\()/g)) {
    const meant = (uses.get(word) ?? []).filter(({ scope: [start, end] }) => start <= from[index] && from[index] < end);
    if (!meant.length) continue;
    // The innermost scope counts.
    const inner = Math.max(...meant.map(({ scope }) => scope[0]));
    const paths = [...new Set(meant.filter(({ scope }) => scope[0] === inner).map(({ path: one }) => one))];
    if (paths.length > 1) throw new Error(`${path}:${lineAt(text, from[index])} cannot be read: \`${word}\` is imported as ${paths.join(' and as ')}. Give the two different names`);
    const [whole] = paths;
    copy(index);
    out += whole;
    for (let i = 1; i <= whole.length; i += 1) back.push(from[index + (i === whole.length ? word.length : 1) - 1]);
    done += word.length;
  }
  copy(code.length);
  back.push(from.at(-1));
  return { code: out, from: back };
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

/** The parts of canonical Rust that only test builds compile, as [start, end] offsets. */
function canonicalTestRanges(code) {
  const ranges = [];
  const attribute = /(?:#\[[^\]]*\])*?#\[(?:cfg\((?:all\()?test\b|(?:tokio::)?test\b)/g;
  const item = /^(?:pub(?:\([^)]*\))? ?)?(?:(?:async|unsafe|extern(?:"")?|default) ?)*(?:const|static|fn|mod|use|impl|struct|enum|trait|type|let|thread_local|macro_rules)\b/;
  for (let match; (match = attribute.exec(code)); ) {
    let at = match.index;
    while (code[at] === '#') at = closing(code, at + 1);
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
const TEST_FILE = /^(?:#!\[[^\]]*\])*?#!\[cfg\(test\)\]/;
export const isTestOnly = (path, masked) => TEST_FILE.test(canonical(masked, true, path).code);

/** The parts of masked Rust that only test builds compile, as [start, end] offsets. */
export function testRanges(path, masked) {
  const { code, from } = canonical(masked, true, path);
  return canonicalTestRanges(code).map(([start, end]) => [from[start], from[Math.min(end, code.length) - 1] + 1]);
}

export const isScript = (path) => /\.(?:[cm]?[jt]s|svelte)$/.test(path);
const parsed = new Map();

/** One Rust file: its mask, what ships and what only test builds compile. */
export function rust(path, text) {
  if (parsed.get(text)?.path !== path) {
    const all = maskRust(path, text);
    let [code, tests, from] = ['', '', 0];
    const whole = canonical(all, true, path);
    for (const [start, end] of isTestOnly(path, all) ? [[0, all.length]] : testRanges(path, all)) {
      code += all.slice(from, start) + blank(all.slice(start, end));
      tests += blank(all.slice(from, start)) + all.slice(start, end);
      from = end;
    }
    // What ships sees no import that only tests have.
    const shipped = canonical(code + all.slice(from), true);
    parsed.set(text, { path, all, shipped: { path, text, ...withPaths(path, text, shipped, shipped) }, tests: { path, text, ...withPaths(path, text, canonical(tests + blank(all.slice(from)), true), whole) } });
  }
  return parsed.get(text);
}

/** Every Rust file but the app's build script, which runs on no user's machine: { path, text, code, from }. */
export function rustFiles(files, part = 'shipped') {
  return [...files].filter(([path]) => path.endsWith('.rs') && path !== 'src-tauri/build.rs').map(([path, text]) => rust(path, text)[part]);
}

/** Every JavaScript, TypeScript and Svelte file whose path fits, in the same form. */
export const scriptFiles = (files, fits) => [...files].filter(([path]) => isScript(path) && fits.test(path))
  .map(([path, text]) => ({ path, text, ...canonical(mask(path, text), false) }));

export const lineAt = (text, offset) => text.slice(0, offset).split('\n').length;
export const squeeze = (text) => text.replace(/\s+/g, ' ').trim();

/** A hit on the canonical text between two offsets, shown as the file has it. */
export function hitAt({ path, text, from }, start, end, more = {}) {
  const shown = squeeze(text.slice(from[start], from[end - 1] + 1));
  return { path, line: lineAt(text, from[start]), at: from[start], key: shown, text: shown, core: '', ...more };
}

/** The file without the given parts of its code. */
function without({ code, from, ...file }, parts) {
  const kept = [];
  let at = 0;
  for (const [start, end] of parts) { kept.push([at, start]); at = Math.max(at, end); }
  kept.push([at, code.length]);
  return { ...file, code: kept.map(([start, end]) => code.slice(start, end)).join(''), from: kept.flatMap(([start, end]) => Array.from(from.slice(start, end))) };
}

// A block of one expression where a value stands: after `|`, `=`, `(` and `,`, alone in another block, or read on with
// `.` or `?`. And the `move` of a closure, which says nothing about what the closure does.
const VALUE = /(?:\bmove ?(?=\|)|(?<=\{)\{([^;{}]+)\}(?=\})|(?<=[|=(,])(?:unsafe ?)?\{([^;{}]+)\}|(?<=[|=(,;{}]|^)(?:async(?: move)? ?\{([^;{}]+)\}\.await\b|(?:unsafe ?)?\{([^;{}]+)\}(?=[.?])))/g;

/** The file with such blocks written as the expression alone. */
function plain(file) {
  const parts = [...file.code.matchAll(VALUE)].flatMap((match) => {
    if (match[0].startsWith('move')) return [[match.index, match.index + match[0].length]];
    const open = match.index + match[0].indexOf('{');
    const close = match.index + match[0].lastIndexOf('}');
    return [[match.index, open + 1], [close, match.index + match[0].length]];
  });
  return parts.length ? plain(without(file, parts)) : file;
}

/** Where the `match`, `if` or `while` begins whose body opens at this offset. `from` is where its surroundings begin. */
function bodyOf(code, from, at) {
  let depth = 0;
  for (let i = at - 1; i >= from; i -= 1) {
    if (')]}'.includes(code[i])) depth += 1;
    else if ('([{'.includes(code[i])) depth -= 1;
    else if (!depth && /[,;]/.test(code[i])) return undefined;
    else if (!depth && !/[\w.]/.test(code[i - 1] ?? '') && /^(?:match|if|while)\b/.test(code.slice(i, i + 6))) return i;
  }
  return undefined;
}

/** Where the block that opens at this offset ends, with each `else` behind it. */
function lastBlock(code, at) {
  let end = closing(code, at);
  while (/^ ?else\b/.test(code.slice(end, end + 6))) {
    while (end < code.length && code[end] !== '{') end = /[([]/.test(code[end]) ? closing(code, end) : end + 1;
    end = closing(code, end);
  }
  return end;
}

/**
 * The file in parts that hold no block inside a call or a closure: what is around those blocks, so that a chain is one
 * statement, and the inside of each, read the same way. A `match` or an `if` inside a call is such a part as a whole.
 */
function readings(file) {
  const { code } = file;
  const parts = [];
  const open = [];
  for (let at = 0; at < code.length; at += 1) {
    if (')]}'.includes(code[at])) open.pop();
    if (!'([{'.includes(code[at])) continue;
    const inCall = open.length > 0 && code[open.at(-1)] !== '{';
    if (code[at] !== '{' || !(inCall || /\|(?:->[\w:<>&', ]+)?$/.test(code.slice(Math.max(0, at - 80), at)))) {
      open.push(at);
      continue;
    }
    const head = inCall ? bodyOf(code, open.at(-1) + 1, at) : undefined;
    while (head !== undefined && parts.at(-1)?.cut[0] >= head) parts.pop();
    const end = head === undefined ? closing(code, at) : lastBlock(code, at);
    parts.push(head === undefined ? { cut: [at, end], inside: [at + 1, end - 1] } : { cut: [head, end], inside: [head, end] });
    at = end - 1;
  }
  return [without(file, parts.map(({ cut }) => cut)), ...parts.flatMap(({ inside: [start, end] }) => readings(without(file, [[0, start], [end, code.length]])))];
}

/** What `find` finds in the files: it gets the code of each reading and gives [start, end] pairs. */
const hitsIn = (files, find) => files.flatMap((file) => readings(plain(file)).flatMap((reading) => find(reading.code)
  // An edit in a block inside the hit is no part of the hit's own mistake, so the hit stays the old one.
  .map(([start, end]) => hitAt(reading, start, end, { key: reading.code.slice(start, end) }))).sort((a, b) => a.at - b.at));

const ends = (match) => [match.index, match.index + match[0].length];

/** Every place in the files that matches. `until` gets the end of a match and says where the hit ends, or nothing if it is none. */
export const matchHits = (files, pattern, until = (code, end) => end) => hitsIn(files, (code) => [...code.matchAll(pattern)].map(ends).map(([start, end]) => [start, until(code, end)]).filter(([, end]) => end));

/** The statements that match, each once. */
export const statementHits = (files, pattern) => hitsIn(files, (code) => [...code.matchAll(/[^;{}]+[;{}]?/g)].filter(([statement]) => pattern.test(statement)).map(ends));

/** A rule's scan over shipped Rust, one statement at a time. */
export const rustStatements = (pattern, skip = () => false) => (files) => statementHits(rustFiles(files).filter(({ path }) => !skip(path)), pattern);

/** Splits at the commas that are not inside brackets. Between the parameters of a function `<` is a bracket too. */
export function splitArguments(text, types = false) {
  const parts = [''];
  let depth = 0;
  let angles = 0;
  let last = '';
  for (const char of text) {
    if ('([{'.includes(char)) depth += 1;
    if (')]}'.includes(char)) depth -= 1;
    // Inside other brackets it may be a shift, as in `[u8; 1 << 4]`, and nothing is split there anyway.
    if (types && !depth && char === '<') angles += 1;
    if (types && !depth && char === '>' && last !== '-') angles -= 1;
    last = char;
    if (char === ',' && depth === 0 && angles === 0) parts.push('');
    else parts[parts.length - 1] += char;
  }
  return parts;
}

/** The type an `impl` or a `trait` is for, from the text before its brace. */
export const implType = (head) => head.match(/^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(?:impl|trait)\b([^]*)$/)?.[1]
  .replace(/^\s*<(?:->|[^<>]|<(?:->|[^<>]|<[^<>]*>)*>)*>/, '').replace(/^.*\bfor\b(?!\s*<)/s, '').match(/[\w:]+/)?.[0].split('::').at(-1);

/** Where the parameters of the function whose name ends at `at` start and end, and the offset of its body's brace, or -1. */
export function functionParts(code, at) {
  let open = at;
  // The bounds of a type parameter may hold brackets and arrows of their own.
  for (let depth = 0; open < code.length && (depth || code[open] !== '('); open += 1) {
    if (depth && /[([{]/.test(code[open])) open = closing(code, open) - 1;
    else depth += code[open] === '<' ? 1 : code[open] === '>' && !/[-=]/.test(code[open - 1]) ? -1 : 0;
  }
  const afterParameters = closing(code, open);
  let body = afterParameters;
  while (body < code.length && !/[{;]/.test(code[body])) body = /[([]/.test(code[body]) ? closing(code, body) : body + 1;
  return { open, afterParameters, body: code[body] === '{' ? body : -1 };
}

const functionsOf = new WeakMap();

/** Every shipped function: its name, `impl` type, parameters, return type and body offsets. */
export function rustFunctions(files) {
  if (functionsOf.has(files)) return functionsOf.get(files);
  const functions = [];
  functionsOf.set(files, functions);
  for (const file of rustFiles(files)) {
    const { code } = file;
    const impls = [...code.matchAll(/(?<=^|[;{}\]])(?:pub(?:\([^)]*\))? ?)?(?:unsafe )?(?:impl|trait)\b[^{;]*\{/g)].map((match) => ({
      type: implType(match[0].slice(0, -1)),
      start: match.index,
      end: closing(code, match.index + match[0].length - 1),
    }));
    for (const match of code.matchAll(/\bfn (\w+)/g)) {
      const { open, afterParameters, body: bodyAt } = functionParts(code, match.index + match[0].length);
      if (bodyAt < 0) continue;
      let head = match.index;
      while (head > 0 && !/[;{}]/.test(code[head - 1])) head -= 1;
      const parameters = splitArguments(code.slice(open + 1, afterParameters - 1), true).filter(Boolean);
      functions.push({
        file,
        name: match[1],
        type: impls.findLast(({ start, end }) => start < match.index && match.index < end)?.type,
        start: match.index,
        attributes: code.slice(head, match.index),
        async: /\basync (?:unsafe )?$/.test(code.slice(head, match.index)) || /\bFuture\b/.test(code.slice(afterParameters, bodyAt)),
        method: /^(?:&(?:'\w+ )?(?:mut )?)?self\b/.test(parameters[0] ?? ''),
        parameters,
        returns: code.slice(afterParameters, bodyAt),
        body: bodyAt,
        end: closing(code, bodyAt),
      });
    }
  }
  return functions;
}

const callsOf = new WeakMap();
const CALL = /(\.)?(?:\b(\w+)::)?\b([a-z_]\w*)\(/g;
const NOT_CALLS = new Set(['if', 'while', 'match', 'for', 'return', 'in', 'fn', 'move', 'loop', 'let', 'else', 'mut', 'ref', 'as']);

/**
 * Finds what a call may run: every function that its last name can mean, for a rule to judge by the worst. Only
 * a name without a path that this file defines, a method of `self` and a module that has the function are sure.
 */
export function callFinder(functions) {
  const named = Map.groupBy(functions, ({ name }) => name);
  const inModule = (module) => ({ file }) => file.path.endsWith(`/${module.replace(/^\w+_lib$/, 'lib')}.rs`) || file.path.endsWith(`/${module}/mod.rs`) || file.code.includes(`mod ${module}{`);
  const orAll = (some, all) => (some.length ? some : all);
  const targets = (caller, method, qualifier, called) => {
    const here = ({ file }) => file === caller.file;
    const all = named.get(called) ?? [];
    if (method) {
      const own = /\bself$/.test(method) ? all.filter(({ type }) => type && type === caller.type) : [];
      return orAll(orAll(own.filter(here), own), all.filter((target) => target.method));
    }
    if (/^[A-Z]/.test(qualifier)) return all.filter(({ type }) => type === (qualifier === 'Self' ? caller.type : qualifier));
    const free = all.filter(({ type }) => !type);
    if (!qualifier) return orAll(free.filter(here), free);
    const there = free.filter(inModule(qualifier));
    // A module that no file here has, such as `fs`, may mean code that this scan does not read.
    if (!there.length && !['super', 'crate', 'self'].includes(qualifier)) free.elsewhere = true;
    return orAll(there, free);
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
      if (NOT_CALLS.has(name) || /\bfn $/.test(code.slice(Math.max(0, match.index - 8), match.index))) continue;
      const end = closing(code, open);
      calls.push({
        name,
        start: match.index,
        open,
        end,
        targets: targets(caller, dot && code.slice(Math.max(0, match.index - 40), match.index), qualifier, name),
        arguments: splitArguments(code.slice(open + 1, end - 1)),
      });
    }
    return calls;
  };
}
