import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import katex from 'katex';
import MarkdownIt from 'markdown-it';
import markdownItMark from 'markdown-it-mark';
import markdownItSub from 'markdown-it-sub';
import markdownItSup from 'markdown-it-sup';
import { transformWithEsbuild } from 'vite';

// Pins how the editor's markdown-it, KaTeX and Mermaid behave, so a major upgrade of any of
// them that changes what a note renders as fails here first.

const source = await readFile(new URL('../src/lib/editor/markdown.ts', import.meta.url), 'utf8');
const { code } = await transformWithEsbuild(source, 'markdown.ts', { loader: 'ts', format: 'esm', target: 'esnext' });
const { createEditorParser, mermaidOptions } = await import(`data:text/javascript;base64,${Buffer.from(code).toString('base64')}`);
const editorSource = await readFile(new URL('../src/lib/components/Editor.svelte', import.meta.url), 'utf8');

// The parser Editor.svelte builds, from the same class and plugins.
const parser = createEditorParser(MarkdownIt, markdownItMark, markdownItSup, markdownItSub);
const render = (markdown) => parser.render(markdown);

test('the editor parser renders highlight, superscript, subscript and strikethrough', () => {
  assert.equal(render('==a=='), '<p><mark>a</mark></p>\n');
  assert.equal(render('x^2^'), '<p>x<sup>2</sup></p>\n');
  assert.equal(render('H~2~O'), '<p>H<sub>2</sub>O</p>\n');
  assert.equal(render('~~a~~'), '<p><s>a</s></p>\n');
});

test('the editor parser leaves bare URLs and single line breaks as they are', () => {
  // linkify and breaks stay off.
  assert.equal(render('See https://example.com now'), '<p>See https://example.com now</p>\n');
  assert.equal(render('one\ntwo'), '<p>one\ntwo</p>\n');
});

test('the editor parser keeps tab-indented text as a paragraph, not code', () => {
  const html = render('Intro\n\n\tindented text');

  assert.equal(html, '<p>Intro</p>\n<p>indented text</p>\n');
  assert.doesNotMatch(html, /<pre/);
});

test('the editor parser renders tables and mermaid fences', () => {
  const table = render('| a | b |\n| --- | --- |\n| 1 | 2 |');
  assert.match(table, /^<table>\n<thead>\n<tr>\n<th>a<\/th>\n<th>b<\/th>/);
  assert.match(table, /<tbody>\n<tr>\n<td>1<\/td>\n<td>2<\/td>\n<\/tr>\n<\/tbody>\n<\/table>\n$/);

  assert.equal(
    render('```mermaid\nflowchart TD\n a-->b\n```'),
    '<pre><code class="language-mermaid">flowchart TD\n a--&gt;b\n</code></pre>\n',
  );
});

test('the editor parser passes the sentinels markdownToHtml inserts through unchanged', () => {
  // Each one as markdownToHtml inserts it: the two divs between blank lines, the task in a list item.
  assert.equal(
    render('Before\n\n<div data-empty-para></div>\n\nAfter'),
    '<p>Before</p>\n<div data-empty-para></div>\n<p>After</p>\n',
  );
  assert.equal(
    render('Before\n\n<div data-img-gap></div>\n\n![x](a.png)'),
    '<p>Before</p>\n<div data-img-gap></div>\n<p><img src="a.png" alt="x"></p>\n',
  );
  assert.equal(render('- <tiptask checked="true">x</tiptask>'), '<ul>\n<li><tiptask checked="true">x</tiptask></li>\n</ul>\n');
});

test('the editor builds its parser with new, through createEditorParser', () => {
  // A class constructor throws when called without new, so this fails if the parser is built by a bare call.
  class NewOnly extends MarkdownIt {}
  const strict = createEditorParser(NewOnly, markdownItMark, markdownItSup, markdownItSub);
  assert.ok(strict instanceof NewOnly);
  assert.equal(strict.render('==a=='), '<p><mark>a</mark></p>\n');

  assert.match(editorSource, /const mdit = createEditorParser\(MarkdownIt, markdownItMark, markdownItSup, markdownItSub\);/);
  assert.doesNotMatch(editorSource, /(?<!new\s)\bMarkdownIt\(/);
});

test('KaTeX marks display math as display and inline math as inline', () => {
  assert.match(katex.renderToString('x^2', { displayMode: true, throwOnError: false }), /katex-display/);
  assert.doesNotMatch(katex.renderToString('x^2', { displayMode: false, throwOnError: false }), /katex-display/);
});

test('KaTeX renders an invalid formula as an error, or throws a ParseError when asked to', () => {
  let html = '';
  assert.doesNotThrow(() => {
    html = katex.renderToString('\\frac{', { throwOnError: false });
  });
  assert.match(html, /katex-error/);

  assert.equal(typeof katex.ParseError, 'function');
  assert.throws(() => katex.renderToString('\\frac{', { throwOnError: true }), katex.ParseError);
});

test('Editor.svelte still calls KaTeX that way and loads its stylesheet', () => {
  // renderKatex and renderMathPreview.
  assert.equal(editorSource.match(/katex\.renderToString\(tex, \{ displayMode, throwOnError: false \}\)/g)?.length, 2);
  assert.match(editorSource, /^\s*import 'katex\/dist\/katex\.min\.css';$/m);
});

test('Mermaid in strict mode accepts a valid diagram and rejects an invalid one', async () => {
  // As loadMermaid in Editor.svelte loads it, with its options for the light theme.
  const mermaid = (await import('mermaid')).default;
  mermaid.initialize(mermaidOptions(false));

  assert.ok(await mermaid.parse('flowchart TD\n a-->b', { suppressErrors: true }));
  assert.equal(await mermaid.parse('wrong\n a-->b', { suppressErrors: true }), false);
});

test('Editor.svelte loads Mermaid only on demand, in strict mode', () => {
  const start = editorSource.indexOf('function loadMermaid()');
  const end = editorSource.indexOf('return mermaidPromise;', start);
  assert.ok(start >= 0 && end > start, 'loadMermaid is in Editor.svelte');
  const loader = editorSource.slice(start, end);

  assert.match(loader, /import\('mermaid'\)/);
  assert.match(loader, /\.default\b/);
  // loadMermaid passes mermaidOptions, for the theme the app shows, and nothing else configures Mermaid.
  assert.match(
    loader,
    /const isDark = document\.documentElement\.classList\.contains\('dark'\);\s*lib\.initialize\(mermaidOptions\(isDark\)\);/,
  );
  assert.equal(editorSource.match(/\.initialize\(/g)?.length, 1);
  assert.doesNotMatch(editorSource, /\b(?:setConfig|updateSiteConfig)\(/);
  for (const isDark of [false, true]) {
    assert.equal(mermaidOptions(isDark).startOnLoad, false);
    assert.equal(mermaidOptions(isDark).securityLevel, 'strict');
  }
  // loadMermaid's dynamic import is the only one, and no static import loads Mermaid with the editor.
  assert.equal(editorSource.match(/import\(\s*['"]mermaid/g)?.length, 1);
  assert.doesNotMatch(editorSource, /^\s*import\s+(?:[^'"();]*\sfrom\s+)?['"]mermaid(?:\/[^'"]*)?['"]/m);
});
