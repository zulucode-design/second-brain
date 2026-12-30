// Catches a lint switched off in Rust, in Cargo.toml or by a flag in a script, in CI or in Cargo's configuration, a
// guard rule, sample or clippy ban that is gone, and a changed lock order.
// Does not see a rule or a sample that was only edited, or a clippy.toml that clippy no longer finds.
import { bannedPaths, hitAt, lineAt, rustFiles } from '../source.mjs';
import { STATE, stateLocks } from '../locks.mjs';
import { ORDER } from './lock-order.mjs';

// The lints the project relies on, and the groups that hold them.
const LINTS = String.raw`(?:disallowed_\w+|await_holding_\w+|let_underscore_\w+|all|style|suspicious|correctness|restriction)`;
const PLAIN = '(?:warnings|unused|unused_must_use)';
const BANNED = new RegExp(String.raw`#!?\[(?:cfg_attr\([^\]]*?)?\b(?:allow|expect)\([^\]]*\b(?:clippy::${LINTS}|${PLAIN})\b[^\]]*\]`, 'g');
const NAME = `["']?(?:${LINTS}|${PLAIN})["']?`;
const SWITCHED_OFF = new RegExp(String.raw`^[ \t]*(?:[\w.]+\.)?${NAME}(?:\.level)?[ \t]*=[ \t]*(?:\{[^}\n]*\blevel[ \t]*=[ \t]*)?["']allow["']|^\[[\w.]*lints\.\w+\.${NAME}\][^[]*?^level[ \t]*=[ \t]*["']allow["']`, 'gm');
const FLAG = new RegExp(String.raw`(?:-A|--allow)["',\s=]*(?:clippy::${LINTS}|${PLAIN})\b`, 'g');
const order = (files) => JSON.parse(files.get(ORDER) ?? '{"order":[]}').order;

export default {
  reads: /\.rs$|(?:clippy|Cargo)\.toml$|^scripts\/|^tests\/fixtures\/guard\/|^package\.json$|^\.github\/|(?:^|\/)\.cargo\//,
  forms: ['bypassed-guard/safety-guard-fails-open', 'weak-test/check-script-never-proven'],
  say: 'Keep the check and fix what it found. If a check really has to go, say why in scripts/guard.mjs: `// guard-allow weakened-guard: <the name shown>: <reason>`.',
  scan(files, base) {
    const hits = rustFiles(files).flatMap((file) => [...file.code.matchAll(BANNED)].map((match) => {
      // It belongs to the function it stands before.
      const end = match.index + match[0].length;
      const next = end + file.code.slice(end).search(/[;{]|$/);
      return hitAt(file, match.index, end, { core: undefined, ...(match[0][1] === '[' && file.code[next] === '{' && { at: file.from[next] + 1 }) });
    }));
    for (const [path, text] of files) {
      const pattern = /(?:^|\/)Cargo\.toml$/.test(path) ? SWITCHED_OFF : /^scripts\/(?!guard\/)|^package\.json$|^\.github\/|(?:^|\/)\.cargo\//.test(path) && FLAG;
      if (pattern) for (const { 0: shown, index } of text.matchAll(pattern)) hits.push({ path, line: lineAt(text, index), key: shown.trim(), text: shown.trim() });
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
