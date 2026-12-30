// Catches a lint switched off in Rust or in Cargo.toml, a guard rule, sample or clippy ban that is gone, and a
// changed lock order.
// Does not see a rule or a sample that was only edited, or a flag on a command line, such as `-A` in a script or
// in CI.
import { bannedPaths, lineAt, rustFiles, squeeze } from '../source.mjs';
import { STATE, stateLocks } from '../locks.mjs';
import { ORDER } from './lock-order.mjs';

// The lints the project relies on, and the groups that hold them.
const LINTS = String.raw`(?:disallowed_\w+|await_holding_\w+|all|style|suspicious)`;
const BANNED = new RegExp(String.raw`#!?\[(?:cfg_attr\s*\([^\]]*?)?\b(?:allow|expect)\s*\([^\]]*\b(?:clippy::${LINTS}|warnings)\b[^\]]*\]`, 'g');
const SWITCHED_OFF = new RegExp(String.raw`^[ \t]*(?:${LINTS}|warnings)\s*=\s*(?:\{[^}\n]*\blevel\s*=\s*)?"allow"`, 'gm');
const order = (files) => JSON.parse(files.get(ORDER) ?? '{"order":[]}').order;

export default {
  reads: /\.rs$|(?:clippy|Cargo)\.toml$|^scripts\/guard\/|^tests\/fixtures\/guard\//,
  forms: ['bypassed-guard/safety-guard-fails-open', 'weak-test/check-script-never-proven'],
  say: 'Keep the check and fix what it found. If a check really has to go, say why in scripts/guard.mjs: `// guard-allow weakened-guard: <the name shown>: <reason>`.',
  scan(files, base) {
    const hits = rustFiles(files).flatMap(({ path, text, code }) => [...code.matchAll(BANNED)].map((match) => {
      const shown = squeeze(text.slice(match.index, match.index + match[0].length));
      // It belongs to the function it stands before.
      const next = match.index + match[0].length + code.slice(match.index + match[0].length).search(/[;{]|$/);
      return { path, line: lineAt(text, match.index), at: match[0][1] === '[' && code[next] === '{' ? next + 1 : match.index, key: shown, text: shown };
    }));
    for (const [path, text] of files) {
      if (/(?:^|\/)Cargo\.toml$/.test(path)) for (const [shown] of text.matchAll(SWITCHED_OFF)) hits.push({ path, line: lineAt(text, text.indexOf(shown)), key: shown.trim(), text: shown.trim() });
    }
    if (!base) return hits;
    const gone = (name) => hits.push({ path: 'scripts/guard.mjs', line: 1, key: name, name, text: `gone or changed: ${name}` });
    const rules = [...base.keys()].filter((path) => /^scripts\/guard\/rules\/[^/]+\.mjs$/.test(path) && !files.has(path)).map((path) => path.split('/').at(-1).slice(0, -4));
    for (const rule of rules) gone(`rule ${rule}`);
    for (const path of base.keys()) {
      const sample = path.match(/^tests\/fixtures\/guard\/([^/]+)\/([^/]+)$/);
      if (sample && !files.has(path) && !rules.includes(sample[1])) gone(`sample ${sample[1]}/${sample[2]}`);
    }
    const kept = new Set(bannedPaths(files));
    for (const ban of new Set(bannedPaths(base))) if (!kept.has(ban)) gone(`clippy ${ban}`);
    const [now, locks] = [order(files), stateLocks(files.get(STATE))];
    const before = order(base).filter((lock) => now.includes(lock) || locks.includes(lock));
    const after = now.filter((lock) => before.includes(lock));
    before.forEach((lock, index) => { if (after[index] !== lock) gone(`lock ${lock}`); });
    return hits;
  },
};
