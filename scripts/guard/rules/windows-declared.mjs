// Catches a window that a Tauri config or Rust code names and that one system does not declare, shows at launch
// or gives no capability to hide or close.
// Does not see a label held in a variable or put together, or one that only JavaScript names.
import { lineAt, rustFiles } from '../source.mjs';

const SYSTEMS = ['linux', 'windows', 'macos'];
const windowsOf = (source) => JSON.parse(source ?? '{}').app?.windows;

export default {
  reads: /\.rs$|^src-tauri\/(?:capabilities\/.*|tauri[^/]*\.json)$/,
  forms: ['platform/window-not-declared-everywhere', 'lifecycle/window-shown-before-ready'],
  say: 'Declare the window in tauri.<system>.conf.json for every system, start it with "visible": false, and give it a capability file that lets it hide or close.',
  scan(files, before) {
    const base = 'src-tauri/tauri.conf.json';
    if (!files.has(base)) {
      if (before?.has(base)) throw new Error(`${base} is gone, so the windows cannot be checked`);
      return [];
    }
    const labels = new Set((windowsOf(files.get(base)) ?? []).map(({ label = 'main' }) => label));
    for (const system of SYSTEMS) for (const { label = 'main' } of windowsOf(files.get(`src-tauri/tauri.${system}.conf.json`)) ?? []) labels.add(label);
    const matches = (pattern) => rustFiles(files).flatMap(({ text, code }) => [...text.matchAll(pattern)].filter(({ index }) => code[index].trim()));
    const constants = matches(/\bconst\s+(\w+)\s*:\s*&(?:'static\s+)?str\s*=\s*"([\w-]+)"/g);
    for (const [, label, constant] of matches(/\b(?:get_webview_window\s*\(|WebviewWindowBuilder(?:::<[^>]*>)?::new\s*\([^,;]*,)\s*(?:"([\w-]+)"|(?:\w+::)*([A-Z]\w*))/g)) {
      if (label) labels.add(label);
      for (const [, name, value] of constants) if (name === constant) labels.add(value);
    }
    const capabilities = [...files].filter(([path]) => /^src-tauri\/capabilities\/[^/]+\.json$/.test(path)).map(([, text]) => JSON.parse(text));
    const hits = [];
    for (const system of SYSTEMS) {
      // Tauri replaces the base list with the system's own, so a window left out of it is gone.
      const own = `src-tauri/tauri.${system}.conf.json`;
      const windows = windowsOf(files.get(own));
      const path = windows ? own : base;
      for (const label of labels) {
        const add = (what) => hits.push({ path, line: Math.max(1, lineAt(files.get(path), files.get(path).indexOf(`"${label}"`))), key: `${system} ${label} ${what}`, text: `${system}: the window "${label}" ${what}` });
        const window = (windows ?? windowsOf(files.get(base)) ?? []).find((entry) => (entry.label ?? 'main') === label);
        const granted = capabilities.filter((entry) => entry.windows?.some((name) => name === label || name === '*')
          && (entry.platforms ?? SYSTEMS).some((name) => name.toLowerCase() === system)).flatMap(({ permissions }) => permissions.map((permission) => permission.identifier ?? permission));
        if (!window) {
          add('is not declared');
          continue;
        }
        if (label !== 'main' && window.visible !== false) add('shows itself at launch');
        if (!granted.length) add('has no capability');
        else if (label !== 'main' && !granted.some((permission) => /allow-(hide|close)$/.test(permission))) add('may neither hide nor close');
      }
    }
    return hits;
  },
};
