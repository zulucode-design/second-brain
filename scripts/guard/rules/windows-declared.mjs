// Catches a window that a Tauri config or Rust code names and that one system does not declare, shows at launch
// or gives no capability to hide or close. It also reports every setting beside these that it does not know, for
// Tauri may leave a window or a capability out because of one.
// Does not see a label held in a variable or put together, one that is only compared or sent to, or one that only
// JavaScript names.
import { lineAt, rustFiles } from '../source.mjs';

// The two that ADR 0012 supports. What macOS would need holds nothing up.
const SYSTEMS = ['linux', 'windows'];
const BASE = 'src-tauri/tauri.conf.json';
const configOf = (system) => `src-tauri/tauri.${system}.conf.json`;
// The settings this rule was written for. Read what another one does to a window before you add it.
const KNOWN = {
  app: ['windows', 'security'],
  security: ['csp', 'assetProtocol'],
  window: ['label', 'title', 'url', 'width', 'height', 'minWidth', 'minHeight', 'resizable', 'fullscreen', 'decorations', 'alwaysOnTop', 'skipTaskbar', 'center', 'focus', 'visible', 'dragDropEnabled', 'titleBarStyle', 'hiddenTitle', 'trafficLightPosition'],
  capability: ['$schema', 'identifier', 'description', 'platforms', 'windows', 'permissions'],
};

export default {
  reads: /\.rs$|^src-tauri\/(?:capabilities\/|tauri[^/]*$)/i,
  forms: ['platform/window-not-declared-everywhere', 'lifecycle/window-shown-before-ready'],
  say: 'Declare the window in tauri.<system>.conf.json for every system, start it with "visible": false, and give it a capability file that lets it hide or close. For a setting the rule does not know, teach it that setting in scripts/guard/rules/windows-declared.mjs.',
  scan(files, before) {
    if (!files.has(BASE)) {
      if (before?.has(BASE)) throw new Error(`${BASE} is gone, so the windows cannot be checked`);
      return [];
    }
    const hits = [];
    // JSON takes no comment, so an exception for one of these names it in scripts/guard.mjs.
    const strange = (path, what) => hits.push({ path: 'scripts/guard.mjs', line: 1, key: `${path} ${what}`, name: `${path} ${what}`, text: `${path}: this rule does not know ${what}` });
    const know = (path, kind, value = {}) => { for (const key of Object.keys(value)) if (!KNOWN[kind].includes(key)) strange(path, `the ${kind} setting ${key}`); };
    const parsed = (path) => {
      try {
        return JSON.parse(files.get(path) ?? '{}');
      } catch (error) {
        throw new Error(`${path} cannot be read: ${error.message}`);
      }
    };
    const paths = [...files.keys()].filter((path) => /^src-tauri\/(?:capabilities\/|tauri[^/]*$)/i.test(path) && path !== configOf('macos'));
    const configs = [BASE, ...SYSTEMS.map(configOf)];
    const windowsOf = new Map(configs.map((path) => {
      const { app } = parsed(path);
      know(path, 'app', app);
      know(path, 'security', app?.security);
      for (const window of app?.windows ?? []) {
        know(path, 'window', window);
        // A capability is for the app's own pages unless it says otherwise.
        if (/^[a-z][\w+.-]*:/i.test(window.url ?? '')) strange(path, `the address ${window.url} of a window`);
      }
      return [path, app?.windows];
    }));
    const capabilities = [];
    for (const path of paths) {
      if (configs.includes(path)) continue;
      if (!path.endsWith('.json')) strange(path, 'this kind of file');
      else if (!path.startsWith('src-tauri/capabilities/')) {
        if (parsed(path).app) strange(path, 'the setting app in this file');
      } else {
        const capability = parsed(path);
        know(path, 'capability', capability);
        for (const permission of capability.permissions ?? []) {
          if (typeof permission !== 'string') strange(path, `the permission ${JSON.stringify(permission)}`);
          else if (/(?:^|:)deny-/.test(permission)) strange(path, `the permission ${permission}`);
        }
        capabilities.push(capability);
      }
    }

    const labels = new Set([...windowsOf.values()].flatMap((windows) => (windows ?? []).map(({ label = 'main' }) => label)));
    // Each match, with the text that stands in quotes right after it.
    const matches = (pattern) => rustFiles(files).flatMap(({ text, code, from }) => [...code.matchAll(pattern)].map((match) => [match[1], text.slice(from[match.index + match[0].length]).match(/^"([\w-]+)"/)?.[1]]));
    const constants = matches(/\b(?:const|static) (\w+):&(?:'static )?str=/g);
    for (const [constant, label] of matches(/\b(?:get_(?:webview_)?window\(|(?:Window|WebviewWindow)(?:Builder::new|::builder)\([^,;]*,)&?(?:(?:\w+::)*([A-Z]\w*))?/g)) {
      if (label) labels.add(label);
      for (const [name, value] of constants) if (value && name === constant) labels.add(value);
    }
    for (const system of SYSTEMS) {
      // Tauri replaces the base list with the system's own, so a window left out of it is gone.
      const windows = windowsOf.get(configOf(system));
      const path = windows ? configOf(system) : BASE;
      for (const label of labels) {
        const add = (what) => hits.push({ path, line: Math.max(1, lineAt(files.get(path), files.get(path).indexOf(`"${label}"`))), key: `${system} ${label} ${what}`, text: `${system}: the window "${label}" ${what}` });
        const window = (windows ?? windowsOf.get(BASE) ?? []).find((entry) => (entry.label ?? 'main') === label);
        const granted = capabilities.filter((entry) => entry.windows?.some((name) => name === label || name === '*')
          && (entry.platforms ?? SYSTEMS).some((name) => name.toLowerCase() === system)).flatMap(({ permissions }) => permissions ?? []);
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
