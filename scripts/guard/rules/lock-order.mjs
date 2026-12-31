// Catches two locks of AppState taken against scripts/guard/lock-order.json, also through callees, and a lock that
// the list does not name. What it does not see stands in ../locks.mjs.
import { readFileSync } from 'node:fs';
import { STATE, lockPairs, stateFields, stateLocks } from '../locks.mjs';
import { lineAt } from '../source.mjs';

export const ORDER = 'scripts/guard/lock-order.json';

export default {
  reads: /\.rs$|^scripts\/guard\/lock-order\.json$/,
  forms: ['deadlock/lock-order'],
  say: `Copy the value or the Arc out, release the first lock, then take the next one and check again, as similar_notes.rs::open_index does. If both must be held, take them in the order of ${ORDER}.`,
  scan(files, base) {
    const locks = stateLocks(files.get(STATE));
    if (!locks.length) {
      if (stateLocks(base?.get(STATE)).length) throw new Error(`no lock of AppState was found in ${STATE}. If it moved, tell scripts/guard/locks.mjs`);
      return [];
    }
    // A tree from before the list existed is judged by the one beside this rule.
    const { order, without_order: without = [] } = JSON.parse(files.get(ORDER) ?? readFileSync(new URL('../lock-order.json', import.meta.url), 'utf8'));
    const fields = stateFields(files.get(STATE));
    const hits = [
      ...locks.filter((lock) => !order.includes(lock)).map((lock) => [lock, `AppState.${lock} has no place in ${ORDER}`]),
      // A lock behind another type name would drop out of every check below.
      ...fields.filter(({ name, lock }) => !lock && order.includes(name)).map(({ name }) => name).map((lock) => [lock, `AppState.${lock} is in ${ORDER}, and its type does not show a Mutex or an RwLock`]),
      ...fields.filter(({ name, lock, atomic }) => !lock && !atomic && !order.includes(name) && !without.includes(name)).map(({ name }) => [name, `the type of AppState.${name} shows no lock. Name it under without_order in ${ORDER}, or its lock under order`]),
    ].map(([lock, text]) => ({ path: STATE, line: fields.find(({ name }) => name === lock).line, key: text, text }));
    const { pairs, unresolved } = lockPairs(files, locks);
    const seen = new Set();
    for (const { held, taken, name, file, at, via } of pairs) {
      const key = `${held} > ${taken}`;
      const spot = `${file.path} ${at} ${key}`;
      if (order.indexOf(held) < order.indexOf(taken) || !order.includes(held) || !order.includes(taken) || seen.has(spot)) continue;
      seen.add(spot);
      const how = via ? ` through ${via}()` : '';
      hits.push({ path: file.path, line: lineAt(file.text, file.from[at]), at: file.from[at], key, text: held === taken ? `${name} takes ${taken} again${how} while it holds it` : `${name} takes ${taken}${how} while it holds ${held}` });
    }
    for (const { key, text, file, at } of unresolved) {
      hits.push({ path: file.path, line: lineAt(file.text, file.from[at]), at: file.from[at], key: `unresolved ${key}`, text });
    }
    return hits;
  },
};
