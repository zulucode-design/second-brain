import { lineAt, rustFiles, squeeze } from '../source.mjs';
import { STATE, stateLocks } from '../locks.mjs';
import { ORDER } from './lock-order.mjs';

const BANNED = /#!?\[(?:cfg_attr\([^\]]*?)?\b(?:allow|expect)\([^\]]*\bclippy::(?:disallowed_\w+|await_holding_\w+)[^\]]*\]/g;
const bans = (files) => [...files].filter(([path]) => /(^|\/)\.?clippy\.toml$/.test(path))
  .flatMap(([, text]) => [...text.replace(/^\s*#.*$/gm, '').matchAll(/"((?:\w+::)+\w+)"/g)].map((match) => match[1]));
const order = (files) => JSON.parse(files.get(ORDER) ?? '{"order":[]}').order;

export default {
  reads: /^src-tauri\/src\/.*\.rs$|clippy\.toml$|^scripts\/guard\/|^tests\/fixtures\/guard\//,
  forms: ['bypassed-guard/safety-guard-fails-open', 'weak-test/check-script-never-proven'],
  say: 'Keep the check and fix what it found. If a check really has to go, say why in scripts/guard.mjs: `// guard-allow weakened-guard: <the name shown>: <reason>`.',
  scan(files, base) {
    const hits = rustFiles(files).flatMap(({ path, text, code }) => [...code.matchAll(BANNED)].map((match) => {
      const shown = squeeze(text.slice(match.index, match.index + match[0].length));
      return { path, line: lineAt(text, match.index), key: shown, text: shown };
    }));
    if (!base) return hits;
    const gone = (name) => hits.push({ path: 'scripts/guard.mjs', line: 1, key: name, name, text: `gone or changed: ${name}` });
    const rules = [...base.keys()].filter((path) => /^scripts\/guard\/rules\/[^/]+\.mjs$/.test(path) && !files.has(path)).map((path) => path.split('/').at(-1).slice(0, -4));
    for (const rule of rules) gone(`rule ${rule}`);
    for (const path of base.keys()) {
      const sample = path.match(/^tests\/fixtures\/guard\/([^/]+)\/([^/]+)$/);
      if (sample && !files.has(path) && !rules.includes(sample[1])) gone(`sample ${sample[1]}/${sample[2]}`);
    }
    const kept = new Set(bans(files));
    for (const ban of new Set(bans(base))) if (!kept.has(ban)) gone(`clippy ${ban}`);
    const [now, locks] = [order(files), stateLocks(files.get(STATE))];
    const before = order(base).filter((lock) => now.includes(lock) || locks.includes(lock));
    const after = now.filter((lock) => before.includes(lock));
    before.forEach((lock, index) => { if (after[index] !== lock) gone(`lock ${lock}`); });
    return hits;
  },
};
