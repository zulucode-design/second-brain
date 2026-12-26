import assert from 'node:assert/strict';
import { mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, relative } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { compile } from 'svelte/compiler';
import { build, resolveConfig } from 'vite';

const repo = fileURLToPath(new URL('../', import.meta.url));
// postcss is Vite's own dependency, so reading it through Vite adds none to the project.
const postcss = createRequire(import.meta.resolve('vite'))('postcss');
const VENDOR = /^-(webkit|moz|ms|o)-/;
const MARKER = '--css-minify-prefixes-rule-';

async function* filesUnder(directory) {
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) yield* filesUnder(path);
    else yield path;
  }
}

// The app's own styles, as they reach Vite's CSS minifier: each component's compiled CSS, and the
// global stylesheets. `@import "tailwindcss"` is left out because what it brings is Tailwind's own
// output, not the app's.
async function appStyles() {
  const styles = [];
  for await (const file of filesUnder(join(repo, 'src'))) {
    if (file.endsWith('.svelte')) {
      const source = await readFile(file, 'utf8');
      if (!/<style[\s>]/.test(source)) continue;
      const { css } = compile(source, { filename: file, css: 'external' });
      if (css?.code) styles.push({ file, css: css.code });
    } else if (file.endsWith('.css')) {
      const css = (await readFile(file, 'utf8')).replace(/^@import\s+["']tailwindcss["'];?[^\S\n]*$/gm, '');
      styles.push({ file, css });
    }
  }
  return styles;
}

// Minifies `css` the way the app's production build does: through Vite's own CSS minifier, with
// the CSS target, minifier and Lightning CSS options that the app's Vite config resolves to.
async function minifyLikeTheBuild(css) {
  const app = await resolveConfig({ root: repo, logLevel: 'silent' }, 'build', 'production');
  const directory = await mkdtemp(join(tmpdir(), 'second-brain-css-minify-'));
  try {
    await writeFile(join(directory, 'styles.css'), css);
    await writeFile(join(directory, 'main.js'), "import './styles.css';\n");
    const result = await build({
      root: directory,
      configFile: false,
      logLevel: 'silent',
      // PostCSS looks for its config where the app's build does.
      css: { transformer: app.css.transformer, lightningcss: app.css.lightningcss, postcss: repo },
      build: {
        write: false,
        minify: false,
        cssMinify: app.build.cssMinify,
        cssTarget: app.build.cssTarget,
        rolldownOptions: { input: join(directory, 'main.js') },
      },
    });
    const outputs = (Array.isArray(result) ? result : [result]).flatMap((bundle) => bundle.output);
    const sheets = outputs.filter((chunk) => chunk.type === 'asset' && chunk.fileName.endsWith('.css'));
    assert.equal(sheets.length, 1, 'the styles must come out as one stylesheet');
    return typeof sheets[0].source === 'string' ? sheets[0].source : new TextDecoder().decode(sheets[0].source);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

const declarationsOf = (rule) => rule.nodes.filter((node) => node.type === 'decl').map((decl) => decl.prop.toLowerCase());
const inKeyframes = (rule) => rule.parent?.type === 'atrule' && /keyframes$/i.test(rule.parent.name);

// Vite 8 minifies CSS with Lightning CSS. For some properties, a standard declaration followed by
// its -webkit- form comes out as the -webkit- form alone, which Chromium (WebView2) ignores: the
// search overlay lost its blur on Windows this way.
test('the CSS minifier keeps every standard property the app declares beside its prefixed form', async () => {
  // Each source rule gets its own marker property, so its minified form can be found again even
  // where the minifier rewrites, splits or merges selectors.
  const declared = new Map();
  const marked = (await appStyles()).map(({ file, css }) => {
    const root = postcss.parse(css, { from: file });
    root.walkRules((rule) => {
      if (inKeyframes(rule)) return;
      const marker = `${MARKER}${declared.size}`;
      declared.set(marker, { file: relative(repo, file), selector: rule.selector, props: new Set(declarationsOf(rule)) });
      rule.prepend({ prop: marker, value: '0' });
    });
    return root.toString();
  }).join('\n');

  const minified = new Map();
  postcss.parse(await minifyLikeTheBuild(marked)).walkRules((rule) => {
    if (inKeyframes(rule)) return;
    const props = declarationsOf(rule);
    for (const marker of props.filter((prop) => prop.startsWith(MARKER))) {
      const seen = minified.get(marker) ?? new Set();
      for (const prop of props) seen.add(prop);
      minified.set(marker, seen);
    }
  });

  // Guards against a check that passes because it found nothing to check.
  assert.ok(declared.size > 500, `only ${declared.size} rules were read from src`);
  assert.ok(minified.size > declared.size * 0.9, `only ${minified.size} of ${declared.size} rules were found after minifying`);

  const lost = [];
  for (const [marker, { file, selector, props }] of declared) {
    const kept = minified.get(marker);
    if (!kept) continue;
    for (const prop of props) {
      if (prop.startsWith('-') || kept.has(prop)) continue;
      const prefixed = [...kept].filter((other) => VENDOR.test(other) && other.replace(VENDOR, '') === prop);
      if (prefixed.length) lost.push(`${file}: "${selector}" declares ${prop}, which minifies to ${prefixed.join(', ')} alone`);
    }
  }
  assert.deepEqual(lost, []);
});
