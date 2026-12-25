import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import katex from 'katex';
import MarkdownIt from 'markdown-it';
import markdownItMark from 'markdown-it-mark';
import markdownItSub from 'markdown-it-sub';
import markdownItSup from 'markdown-it-sup';
import { transformWithEsbuild } from 'vite';

// Pins parts of the editor's markdown-it, KaTeX and Mermaid setup that an upgrade could change
// without a type error: the HTML the editor's parser makes for the constructs below, the two ways
// the editor calls KaTeX, how Mermaid parses in strict mode, and the look, layout, theme and label
// widths Mermaid resolves for the diagram types listed in DIAGRAMS. Node has no DOM, so no Mermaid
// drawing is compared here.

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
  // markdown.ts, which Editor.svelte imports statically, takes only Mermaid's types.
  assert.doesNotMatch(source, /^\s*import\s+(?!type\s)(?:[^'"();]*\sfrom\s+)?['"]mermaid(?:\/[^'"]*)?['"]/m);
  assert.doesNotMatch(source, /import\(\s*['"]mermaid/);
});

test('the Mermaid options pin the Mermaid 11 look, layouts and label widths', () => {
  for (const isDark of [false, true]) {
    assert.deepEqual(mermaidOptions(isDark), {
      startOnLoad: false,
      theme: isDark ? 'dark' : 'default',
      securityLevel: 'strict',
      fontFamily: 'inherit',
      look: 'classic',
      flowchart: { layout: 'dagre', wrappingWidth: 200, minNodeWidth: 0 },
      class: { layout: 'dagre' },
      state: { layout: 'dagre', wrappingWidth: 200, minNodeWidth: 0 },
      er: { layout: 'dagre' },
      requirement: { layout: 'dagre' },
    });
  }
});

/**
 * What Mermaid resolves for `text` at the diagram's own parse step: the config its renderer reads,
 * with the diagram type's scope set and the diagram's front matter and directives applied, and the
 * data the diagram's db hands the renderer. Mermaid clears that scope when parse returns, so both
 * are read from inside the call parse makes to the diagram type's parser.
 */
async function resolvedAtParse(mermaid, text) {
  // getDiagramFromText returns the diagram type's shared parser, the one parse calls below.
  const { parser } = await mermaid.mermaidAPI.getDiagramFromText(text);
  const parse = parser.parse;
  let seen;
  parser.parse = async function (...args) {
    const result = await parse.apply(this, args);
    const db = parser.parser?.yy;
    seen ??= { config: mermaid.mermaidAPI.getConfig(), data: typeof db?.getData === 'function' ? db.getData() : undefined };
    return result;
  };
  try {
    const { diagramType } = await mermaid.parse(text);
    assert.ok(seen, `the parse step for ${diagramType} ran without its parser`);
    return { diagramType, ...seen };
  } finally {
    parser.parse = parse;
  }
}

// The diagram types Mermaid 11.17.2 drew whose look or layout a Mermaid 12 default, or a top-level
// layout option, would change: the type, its config section, a text Node can parse without a DOM,
// and the layout its renderer is given. Sequence and Venn renderers read no layout.
const DIAGRAMS = [
  ['flowchart-v2', 'flowchart', 'flowchart TD\n  a --> b', 'dagre'],
  // 11.17.2 registered no ELK layout, so it drew flowchart-elk with dagre.
  ['flowchart-elk', 'flowchart', 'flowchart-elk TD\n  a --> b', 'dagre'],
  ['swimlane', 'swimlane', 'swimlane-beta LR\n  a --> b', 'swimlane'],
  ['classDiagram', 'class', 'classDiagram\n  direction LR', 'dagre'],
  ['stateDiagram', 'state', 'stateDiagram-v2\n  direction LR', 'dagre'],
  ['er', 'er', 'erDiagram\n  A ||--o{ B : x', 'dagre'],
  ['requirement', 'requirement', 'requirementDiagram\n  requirement r {\n  id: 1\n  text: t\n  }', 'dagre'],
  ['mindmap', 'mindmap', 'mindmap\n', 'cose-bilkent'],
  ['sequence', 'sequence', 'sequenceDiagram\n  A->>B: hi', null],
  ['venn', 'venn', 'venn-beta\n  set A\n  set B', null],
];

test('Mermaid resolves the Mermaid 11 look, layout and theme for each diagram type', async () => {
  const mermaid = (await import('mermaid')).default;
  for (const isDark of [false, true]) {
    mermaid.initialize(mermaidOptions(isDark));
    const theme = isDark ? 'dark' : 'default';
    for (const [type, section, text, layout] of DIAGRAMS) {
      const { diagramType, config, data } = await resolvedAtParse(mermaid, text);
      assert.equal(diagramType, type);
      assert.equal(config.look, 'classic', `${type} look`);
      assert.equal(config.theme, theme, `${type} theme`);
      // Where Mermaid 12 gives the section a look or theme of its own, the scope step replaces it.
      assert.ok(config[section], `${type} has a ${section} config section`);
      for (const key of ['look', 'theme']) {
        if (config[section][key] !== undefined) {
          assert.equal(config[section][key], config[key], `${type} ${section}.${key}`);
        }
      }
      // The mindmap renderer takes its layout from its db; the others read the config's.
      if (layout) assert.equal(type === 'mindmap' ? data.config.layout : config.layout, layout, `${type} layout`);
    }
  }
});

test('Mermaid resolves the Mermaid 11 label widths', async () => {
  const mermaid = (await import('mermaid')).default;
  mermaid.initialize(mermaidOptions(false));

  // The shared node shapes wrap a label that has no width of its own at flowchart.wrappingWidth,
  // whatever the diagram type.
  for (const [type, , text] of DIAGRAMS) {
    const { config } = await resolvedAtParse(mermaid, text);
    assert.equal(config.flowchart.wrappingWidth, 200, `${type} flowchart.wrappingWidth`);
  }

  // Flowchart and swimlane nodes get no minimum width, so a short label keeps a narrow node.
  for (const text of ['flowchart TD\n  a --> b', 'swimlane-beta LR\n  a --> b']) {
    const { data } = await resolvedAtParse(mermaid, text);
    const nodes = data.nodes.filter((node) => !node.isGroup);
    assert.ok(nodes.length > 0);
    for (const node of nodes) assert.equal(node.minWidth, 0, `${text.split('\n')[0]} node ${node.id}`);
  }

  // The state db copies these onto each state; Node cannot parse a named state without a DOM.
  const { config } = await resolvedAtParse(mermaid, 'stateDiagram-v2\n  direction LR');
  assert.equal(config.state.wrappingWidth, 200);
  assert.equal(config.state.minNodeWidth, 0);
});

test("a diagram's front matter and init directive still override the editor's Mermaid options", async () => {
  const mermaid = (await import('mermaid')).default;
  mermaid.initialize(mermaidOptions(false));

  const front = await resolvedAtParse(
    mermaid,
    '---\nconfig:\n  look: neo\n  layout: elk\n  theme: forest\n  flowchart:\n    wrappingWidth: 120\n    minNodeWidth: 120\n---\nflowchart TD\n  a --> b',
  );
  assert.equal(front.config.look, 'neo');
  assert.equal(front.config.layout, 'elk');
  assert.equal(front.config.theme, 'forest');
  assert.equal(front.config.flowchart.wrappingWidth, 120);
  const nodes = front.data.nodes.filter((node) => !node.isGroup);
  assert.ok(nodes.length > 0);
  for (const node of nodes) assert.equal(node.minWidth, 120);

  const directive = await resolvedAtParse(
    mermaid,
    '%%{init: {"look": "handDrawn", "flowchart": {"layout": "elk"}}}%%\nflowchart TD\n  a --> b',
  );
  assert.equal(directive.config.look, 'handDrawn');
  assert.equal(directive.config.layout, 'elk');

  const mindmap = await resolvedAtParse(mermaid, '---\nconfig:\n  layout: dagre\n---\nmindmap\n');
  assert.equal(mindmap.data.config.layout, 'dagre');
});
