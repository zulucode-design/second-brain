// The guard reads code with small scanners of its own. Here they are held against real parsers:
// on every script and every Rust file of the repository, and on made-up text full of traps.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'svelte/compiler';
import ts from 'typescript';
import { maskRust, maskScript } from '../scripts/guard/source.mjs';

const root = fileURLToPath(new URL('../', import.meta.url));
// Not from git, which has no repository in CI's container.
const all = ['src', 'scripts', 'tests', 'docs', 'src-tauri/src'].flatMap((folder) => readdirSync(root + folder, { recursive: true }).map((name) => `${folder}/${name.replaceAll('\\', '/')}`))
  .concat('vite.config.ts', 'src-tauri/build.rs');
const paths = (kind) => all.filter((path) => kind.test(path));
const read = (path) => readFileSync(root + path, 'utf8').replace(/\r\n/g, '\n');
const same = (text) => text.replace(/\s/g, ' ');

/** The text with everything blanked that TypeScript's parser does not call code. Null when it finds an error. */
function parsed(text) {
  const source = ts.createSourceFile('x.ts', text, ts.ScriptTarget.Latest, true);
  if (source.parseDiagnostics.length) return null;
  const out = text.split('').fill(' ');
  const show = (from, to) => { for (let at = from; at < to; at += 1) out[at] = text[at]; };
  const { SyntaxKind: Kind } = ts;
  (function visit(node) {
    if (node.kind >= Kind.FirstJSDocNode && node.kind <= Kind.LastJSDocNode) return;
    const children = node.getChildren(source);
    const start = node.getStart(source);
    if (children.length) children.forEach(visit);
    else if ([Kind.StringLiteral, Kind.NoSubstitutionTemplateLiteral, Kind.TemplateTail].includes(node.kind)) { show(start, start + 1); show(node.end - 1, node.end); }
    else if ([Kind.TemplateHead, Kind.TemplateMiddle].includes(node.kind)) { show(start, start + 1); show(node.end - 2, node.end); }
    else if (node.kind === Kind.RegularExpressionLiteral) { show(start, start + 1); show(text.lastIndexOf('/', node.end - 1), node.end); }
    else show(start, node.end);
  })(source);
  return same(out.join(''));
}

/** Fails with the first place where the two differ. */
function agree(name, text, mask, wanted) {
  if (mask === wanted) return;
  let at = 0;
  while (mask[at] === wanted[at]) at += 1;
  assert.fail(`${name}:${text.slice(0, at).split('\n').length}: ${JSON.stringify(text.slice(Math.max(0, at - 60), at + 40))}`);
}

test('the script mask agrees with TypeScript on every script here', () => {
  const scripts = paths(/\.[cm]?[jt]s$/);
  assert.ok(scripts.length > 100);
  for (const path of scripts) {
    const text = read(path);
    agree(path, text, same(maskScript(path, text)), parsed(text));
  }
});

test('the script mask agrees with Svelte on every component here', () => {
  const components = paths(/\.svelte$/);
  assert.ok(components.length > 20);
  for (const path of components) {
    const text = read(path);
    const mask = maskScript(path, text);
    const tree = parse(text, { modern: true });
    for (const script of [tree.instance, tree.module].filter(Boolean)) {
      const [start, end] = [script.content.start, script.content.end];
      agree(path, text.slice(start, end), same(mask.slice(start, end)), parsed(text.slice(start, end)));
    }
    const where = (start) => `${path}:${text.slice(0, start).split('\n').length}`;
    const hidden = (start, end) => { if (mask.slice(start, end).trim()) assert.fail(`${where(start)}: shows ${text.slice(start, end)}`); };
    let names = 0;
    (function visit(node) {
      if (!node || typeof node !== 'object') return;
      if (Array.isArray(node)) return node.forEach(visit);
      if (['Text', 'Comment'].includes(node.type)) hidden(node.start, node.end);
      if (node.type === 'TemplateElement' || (node.type === 'Literal' && (node.regex || typeof node.value === 'string'))) {
        const inner = node.type === 'Literal' ? 1 : 0;
        hidden(node.start + inner, node.regex ? node.start + inner + node.regex.pattern.length : node.end - inner);
      }
      if (node.type === 'Identifier' && text.startsWith(node.name, node.start)) {
        // The name of a directive is markup and code at once.
        names += 1;
        if (!mask.startsWith(node.name, node.start) && !/[\w-]:$/.test(text.slice(Math.max(0, node.start - 12), node.start))) assert.fail(`${where(node.start)}: hides ${node.name}`);
      }
      for (const [key, value] of Object.entries(node)) if (!['metadata', 'parent', 'instance', 'module', 'css', 'loc'].includes(key)) visit(value);
    })(tree.fragment);
    assert.ok(names > 0 || !/\{\w/.test(text.replace(/<(script|style)[^]*?<\/\1>/g, '')), path);
  }
});

test('the script mask agrees with TypeScript on made-up text, wherever that is valid', () => {
  const pieces = ['function () {} ', 'class {} ', 'const b = function () {} ', '= class A {} ', 'of ', 'break', 'continue', 'as B ', 'as C<D> ', 'let c: D[]', 'type E = F', 'async ', 'this ', '\n/x/g.test(a)', '\n/ 3 / ', 'if (a) ', 'while (a) ', 'for (;;) ', 'else ', 'do ', 'return ', 'a.if(b) ', '(a) ', '[a] ', '{ ', '} ', '{} ', '({}) ', '= {} ', 'a ', '1 ', '1. ', 'a++ ', '-- ', 'a! ', '!', 'x = ', '; ', ', ', '(', ')', '=> ', 'typeof ', '? ', ': ',
    '/ 2 ', "/'/ ", '/[/"]/g ', '/`/.test(b) ', '/a\\/(/ ', '// \'\n', '/* ` */ ', "'/' ", '"it\'s" ', '`/` ', '`${', '}` ', '`a${/}/}` ', "'\\'' ", '\n', '() => {} ', 'function f() {} ', 'const a = ', 'a.return ', 'await ', 'case 1: '];
  let seed = 7;
  const next = (size) => { seed = (seed * 1103515245 + 12345) % 2147483648; return Math.floor((seed / 2147483648) * size); };
  let valid = 0;
  let refused = 0;
  for (let round = 0; round < 40000; round += 1) {
    const text = Array.from({ length: 2 + next(6) }, () => pieces[next(pieces.length)]).join('');
    const wanted = parsed(text);
    if (wanted === null) continue;
    valid += 1;
    let mask;
    try {
      mask = maskScript('a.ts', text);
    } catch (error) {
      // To refuse is allowed only where a slash follows what does not settle its meaning.
      assert.match(error.message, /cannot tell a regex from a division/, JSON.stringify(text));
      assert.match(text, /(?:[}>!]|\+\+|--|\n|\b(?:of|break|continue|yield|await)\b)[^]*\//, JSON.stringify(text));
      refused += 1;
      continue;
    }
    agree(JSON.stringify(text), text, same(mask), wanted);
  }
  assert.ok(valid - refused > 1500, `${valid} valid texts, ${refused} refused`);
});

test('a script the mask cannot read is an error, not a guess', () => {
  for (const before of ['const n = function () {}', 'const n = class {}', '{}', 'n++', 'n--', 'const n = m as A<B>', 'n!', 'let n: A\n', 'break\n', 'n = of']) {
    assert.throws(() => maskScript('src/a.ts', `${before} / 2; b(); const c = /x/;`), /src\/a\.ts:\d+ cannot be read: cannot tell a regex from a division here; put brackets round it/, before);
  }
  // No second slash on the line, so only a division fits.
  assert.equal(maskScript('src/a.ts', 'n++ / 2;\nb();'), 'n++ / 2;\nb();');
  const division = 'class A { #in = 6; half() { return this.#in / 2 / this.delete / 3; } }';
  assert.equal(maskScript('src/a.ts', division), division);
  // JavaScript ends a line at these too, and with it a comment.
  for (const mark of ['\r', '\u2028', '\u2029']) assert.throws(() => maskScript('src/a.ts', `// a${mark}b();`), /src\/a\.ts:1 cannot be read: a line end other than a line feed/);
  for (const text of ["a = 'x\nb();", 'a = "x', 'a = `x', 'a = `${b`;', 'f(', 'f(]', 'a }', '{', '/* x', 'a = /x\nb();', 'if (a) /x']) {
    assert.throws(() => maskScript('src/a.ts', text), /src\/a\.ts:\d+ cannot be read/, text);
  }
  for (const text of ['<script>a = (</script>', '<p>{a', "<p>{'a}</p>", '<!-- a', '<style>a']) assert.throws(() => maskScript('src/A.svelte', text), /src\/A\.svelte:\d+ cannot be read/, text);
});

const ODD_RUST = [
  // Each line: the code, and what must be left of it.
  [`fn a<'a>(x: &'a str, y: char) -> bool { y == 'a' || y == '\\'' || y == '"' }`, "fn a<'a>(x: &'a str, y: char) -> bool { y == '' || y == '' || y == '' }"],
  [`let x = ('😀', '\\u{1F600}', b'"', b'\\'', '\\x41', "'"); after();`, `let x = ('', '', '', '', '', ""); after();`],
  ['let x = r#"a "quoted" \\"#; let y = br##"b "# c"##; let z = b"\\""; after();', 'let x = "" ; let y = "" ; let z = ""; after();'],
  ['let x = c"a"; let y = cr#"b""#; let r#type = r"\\"; after();', 'let x = ""; let y = "" ; let r#type = ""; after();'],
  ['a(); /* one /* two */ " still */ b(); // " \' /*\nc();', 'a(); b(); c();'],
  [`'outer: loop { break 'outer; } impl<'a, 'b: 'a> X<'a, 'b> {} f::<'_>('b');`, "'outer: loop { break 'outer; } impl<'a, 'b: 'a> X<'a, 'b> {} f::<'_>('');"],
  ['let x = "two\nlines \\\n // more"; after();', 'let x = ""; after();'],
  [`bar!(#a 'b' "c");`, `bar!(#a '' "");`],
];

test('the Rust mask tells lifetimes, characters and strings apart', () => {
  for (const [text, wanted] of ODD_RUST) {
    const mask = maskRust('a.rs', text);
    assert.equal(mask.length, text.length);
    assert.equal(mask.replace(/(['"])\s+\1/g, '$1$1').replace(/\s+/g, ' ').trim(), wanted);
  }
  for (const text of ['fn a() {', 'a)', '(]', '"a', 'r#"a"', '/* /* */', "let x = 'ab';"]) assert.throws(() => maskRust('src-tauri/src/a.rs', text), /src-tauri\/src\/a\.rs:\d+ cannot be read/, text);
});

test('the Rust mask balances every bracket of every Rust file here', () => {
  const sources = paths(/\.rs$/);
  assert.ok(sources.length > 50);
  for (const path of sources) {
    const text = read(path);
    const mask = maskRust(path, text);
    assert.equal(mask.length, text.length, path);
    assert.doesNotMatch(mask.replace(/"\s*"/g, ''), /["\\]/, path);
  }
});
