// Catches a `WalkDir` or a `read_dir`, also one kept under a name, whose errors go through `flatten`, `flat_map`,
// `filter_map` with `ok`, `map_while`, `if let Ok` or a default, and a failed entry or folder that leads straight to
// `continue` or `return`.
// Does not see an error that is only logged before the loop goes on, a walk that comes back from a helper, or an entry
// that goes through a method or a function which ON_RESULT below does not name: honest code calls those on a name or a
// path made from the entry, as in `name.parse().ok()`.
import { closing, hitAt, matchHits, rustFiles, statementHits } from '../source.mjs';

const WALK = String.raw`(?:\bWalkDir::new\(|\bread_dir\()`;
const DROPS = String.raw`\.(?:flatten\(\)|flat_map\(|(?:filter_map|map_while)\(Result::ok|filter\((?:Result::is_ok|\|[^|]*\|\w+\.is_ok\(\))\))`;
const names = (code, pattern) => [...new Set([...code.matchAll(pattern)].map((match) => match[1]))];

/** The two patterns for one file, with the names it gives to walks and to their entries. */
function patterns(code) {
  const walks = [new RegExp(String.raw`\b(?:let |Ok\()(\w+)(?::[^=;]+)?\)?=(?![^;]*\.(?:collect|count)\b)[^;{}]*${WALK}`, 'g'), /\b(\w+):(?:\w+::)*ReadDir\b/g].flatMap((pattern) => names(code, pattern));
  const walk = `(?:${WALK}${walks.map((name) => String.raw`|(?<![.\w])${name}\b`).join('')})`;
  const entries = names(code, new RegExp(String.raw`\bfor (\w+) in [^;{}]*${walk}`, 'g'));
  const entry = `(?:${['\\w*entry', ...entries].join('|')})`;
  const read = String.raw`[\w:.]*\bread_dir\([^;{}]*`;
  const one = String.raw`${entry}(?:\.\w+\(\))*`;
  return {
    // The closure of a step that can leave out what cannot be read.
    closure: /\.(?:filter_map|map_while)\((?:move ?)?\|([^|]*)\|/g,
    walk: new RegExp(walk),
    statement: new RegExp(String.raw`\.filter_map\((?:\|\w+\|\w+\.ok\(\)|Result::ok)\)|${walk}[^;]*${DROPS}|\bread_dir\([^;]*(?:\.ok\(\);|\.unwrap_or(?:_default)?\()|\b(?:if|while) let (?:Some\()?Ok\((?:\w+|Some\(\w+\))\)+=(?:${read}|${one}\{|\w+\.next(?:_entry)?\(\))`),
    givesUp: new RegExp(String.raw`\blet Ok\(\w+\)=(?:${read}|${one}) ?else\{(?:continue|return(?! Err\b))|\bmatch (?:${read}|${one})\{[^{}]*\bErr\(_\w*\)=>\{?(?:continue|return(?! Err\b))`, 'g'),
  };
}

/** Where the chain of calls that this offset continues begins. */
function chainStart(code, offset) {
  let depth = 0;
  let at = offset;
  for (; at > 0; at -= 1) {
    if (')]}'.includes(code[at - 1])) depth += 1;
    else if (depth && '([{'.includes(code[at - 1])) depth -= 1;
    else if (!depth && /[;{([,=|]/.test(code[at - 1])) break;
  }
  return at;
}

// `ok`, every method of the standard `Result` that gives a result back, and those of common traits that do.
const ON_RESULT = /^\.(ok|and|and_then|as_deref|as_deref_mut|as_mut|as_ref|cloned|copied|flatten|inspect|inspect_err|map|map_err|or|or_else|clone|to_owned|into|borrow|borrow_mut|max|min)\(/;

/** Whether the arms of a `match` turn its own `Err(_)` into nothing. An `Err` in a block or a call inside an arm is another one's. */
function quietArm(arms) {
  let depth = 0;
  for (let at = 0; at < arms.length; at += 1) {
    if (!depth && /^(?:Err\(_\w*\)|_)=>\{?(?:return )?None\b/.test(arms.slice(at, at + 60)) && !/\w/.test(arms[at - 1] ?? '')) return true;
    if ('([{'.includes(arms[at])) depth += 1;
    if (')]}'.includes(arms[at])) depth -= 1;
  }
  return false;
}

/** Whether the body of a closure turns an entry that could not be read into nothing, without a word. */
function leavesOut(body, names) {
  for (const { 0: entry, index } of body.matchAll(new RegExp(`(?<![.\\w])(?:${names.join('|') || '_'})\\b`, 'g'))) {
    let at = index + entry.length;
    // `e.ok()`, also behind other calls on it.
    for (let call; (call = body.slice(at).match(ON_RESULT)); at = closing(body, at + call[0].length - 1)) if (call[1] === 'ok') return true;
    const before = body.slice(0, index).replace(/&(?:mut )?$/, '');
    if (/\bmatch ?$/.test(before) && body[at] === '{' && quietArm(body.slice(at + 1, closing(body, at) - 1))) return true;
    if (/\blet Ok\((?:mut )?\w+\)=$/.test(before)) {
      const failed = body[at] === '{' ? body.slice(closing(body, at)) : body.slice(at);
      if (!/^ ?else\b/.test(failed) || /^ ?else\{(?:return )?None\b/.test(failed)) return true;
    }
  }
  return false;
}

export default {
  forms: ['error-as-answer/incomplete-walk-taken-as-whole'],
  say: 'Keep the errors of the walk and tell the caller that it is incomplete. A walk that skipped a folder must not pass for the whole vault.',
  scan: (files) => rustFiles(files).flatMap((file) => {
    const { closure, walk, statement, givesUp } = patterns(file.code);
    const silent = [...file.code.matchAll(closure)].flatMap((match) => {
      const start = chainStart(file.code, match.index);
      const end = closing(file.code, file.code.indexOf('(', match.index));
      const body = file.code.slice(match.index + match[0].length, end);
      const chain = file.code.slice(start, match.index);
      // `|e| e.ok()` alone is a hit behind any chain, so `statement` has it.
      const known = /^\w+$/.test(match[1]) && match[0].startsWith('.filter_map') && /^\{?\w+\.ok\(\)\}?\)$/.test(body);
      return !known && walk.test(chain) && leavesOut(body, match[1].match(/\w+/g) ?? []) ? [hitAt(file, start, end)] : [];
    });
    const hits = [...statementHits([file], statement), ...matchHits([file], givesUp)];
    return [...hits, ...silent];
  }),
};
