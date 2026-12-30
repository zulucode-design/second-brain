// Which AppState lock is taken while another is held, read from the source.
// It follows named callees, helpers that return a guard and mutexes passed by reference. It works out
// how long a guard lives from Rust's rules for `let`, temporaries, `match` and `if let`.
// A lock that a closure or a trait object takes, or that lies inside another type, is not seen.

import { callFinder, closing, lineAt, maskRust, rustFiles, rustFunctions } from './source.mjs';

export const STATE = 'src-tauri/src/state.rs';
const LOCK_CALLS = 'lock|try_lock|blocking_lock|read|write|try_read|try_write';
const KEEPS_RESULT = /^\.\s*(ok|map_err|as_deref|as_deref_mut|as_ref|as_mut|filter|or_else)\s*\(/;
const YIELDS_GUARD = /^\.\s*(unwrap|expect|unwrap_or_else)\s*\(/;
const CONSUMES_RESULT = /^\.\s*(and_then|map|map_or|map_or_else|is_ok_and|is_some_and)\s*\(/;
// The marks a walk stops at. `drop(x)` ends a guard, and so does a method that takes it by value.
const ENDS_GUARD = /=>|[()[\]{};,]|\bdrop\s*\(\s*(\w+)\s*\)|(?<![.\w])(\w+)(?=\s*\.\s*(?:and_then|map|map_or|map_or_else|is_none_or|is_some_and|is_ok_and)\s*\()/g;
const GUARD_TYPE = /\b\w*Guard\b|\b\w*Lease\b/;

/** AppState's fields: the name, the line, and whether the type shows a lock. */
export function stateFields(text = '') {
  const source = maskRust(STATE, text);
  const start = source.search(/\bstruct AppState\s*\{/);
  if (start < 0) return [];
  const body = source.slice(start, closing(source, source.indexOf('{', start)));
  return [...body.matchAll(/^[ \t]*(?:pub(?:\([^)]*\))? )?(\w+)\s*:([^]*?)(?:,[ \t]*$|\n\})/gm)]
    .map((match) => ({ name: match[1], line: lineAt(source, start + match.index), lock: /\b(?:Mutex|RwLock)</.test(match[2]), atomic: /^\s*(?:[\w:]+::)?Atomic\w+\s*$/.test(match[2]) }));
}
export const stateLocks = (text) => stateFields(text).filter(({ lock }) => lock).map(({ name }) => name);

/** Every place one lock is taken while another is held: { held, taken, name, file, at, via }. */
export function lockPairs(files, locks) {
  if (!locks.length) return { pairs: [], unresolved: [] };
  const field = locks.join('|');
  const functions = rustFunctions(files);
  const callsOf = callFinder(functions);
  const guardTypes = new Set(rustFiles(files).flatMap(({ code }) => [...code.matchAll(/\bstruct (\w+)[^;{]*\{[^}]*\bMutexGuard</g)].map((match) => match[1])));
  const guards = new Set(functions.filter(({ returns }) => GUARD_TYPE.test(returns) || [...returns.matchAll(/\w+/g)].some(([type]) => guardTypes.has(type))));
  const returnsGuard = (fn) => guards.has(fn);
  const direct = new RegExp(`\\.\\s*(${field})\\s*\\.\\s*(${LOCK_CALLS})\\s*\\(\\s*\\)`, 'g');
  const reference = new RegExp(`&\\s*(?:mut\\s+)?[\\w.:<>()\\s]*?\\.\\s*(${field})\\b(?!\\s*[.(\\w])`, 'g');
  const passed = new RegExp(`^&\\s*(?:mut\\s+)?[\\w.:<>()\\s]*\\.\\s*(${field})$`);

  const facts = new Map(functions.map((fn) => {
    const { code } = fn.file;
    const parameters = fn.parameters.map((parameter) => (/&[^,]*\b(?:Mutex|RwLock)</.test(parameter) ? parameter.match(/^(?:mut\s+)?(\w+)\s*:/)?.[1] : undefined));
    const body = code.slice(fn.body, fn.end);
    const aliases = new Map([...body.matchAll(new RegExp(`\\blet\\s+(\\w+)\\s*(?::[^=;]+)?=\\s*&\\s*[\\w.:<>()\\s]*?\\.\\s*(${field})\\s*;`, 'g'))].map((match) => [match[1], match[2]]));
    // Work handed to another thread, or kept for a later event, does not run under these guards.
    const detached = [...body.matchAll(/\b(?:spawn|on_\w+)\s*\(/g)].map((match) => {
      const open = fn.body + match.index + match[0].length - 1;
      return [open, closing(code, open)];
    });
    return [fn, { parameters, aliases, detached, calls: callsOf(fn), given: new Map(), taken: new Set(), returned: new Set() }];
  }));

  // What an argument hands over: a lock by name, or this function's own mutex parameter.
  const handed = (fact, argument) => {
    const name = argument.match(passed)?.[1];
    const local = argument.replace(/^&\s*/, '');
    return name ?? fact.aliases.get(local) ?? (fact.parameters.includes(local) ? `parameter ${local}` : undefined);
  };
  const receiverLocks = (fn, fact) => {
    const { code } = fn.file;
    const found = [];
    for (const match of code.slice(fn.body, fn.end).matchAll(direct)) {
      found.push({ start: fn.body + match.index, end: fn.body + match.index + match[0].length, locks: [match[1]], waits: !match[2].startsWith('try'), guard: true });
    }
    for (const local of [...fact.parameters.filter(Boolean), ...fact.aliases.keys()]) {
      for (const match of code.slice(fn.body, fn.end).matchAll(new RegExp(`(?<![.\\w])${local}\\s*\\.\\s*(${LOCK_CALLS})\\s*\\(\\s*\\)`, 'g'))) {
        found.push({ start: fn.body + match.index, end: fn.body + match.index + match[0].length, locks: [fact.aliases.get(local) ?? `parameter ${local}`], waits: !match[1].startsWith('try'), guard: true });
      }
    }
    return found;
  };

  for (const [fn, fact] of facts) fact.own = receiverLocks(fn, fact);
  const inDetached = (fact, at) => fact.detached.find(([start, end]) => start < at && at < end);

  // What each function may wait for, what its result still holds, and which locks its mutex
  // parameters stand for, until a pass adds nothing.
  for (let changed = true; changed; ) {
    changed = false;
    const add = (set, values) => {
      for (const value of values) if (!set.has(value)) { set.add(value); changed = true; }
    };
    for (const [fn, fact] of facts) {
      const guard = returnsGuard(fn);
      for (const { locks: names, waits, start } of fact.own) {
        if (inDetached(fact, start)) continue;
        if (waits) add(fact.taken, names.filter((name) => !name.startsWith('parameter ')));
        if (guard) add(fact.returned, names.filter((name) => !name.startsWith('parameter ')));
      }
      for (const call of fact.calls) {
        const given = call.arguments.map((argument) => handed(fact, argument));
        for (const target of call.targets) {
          const other = facts.get(target);
          const shift = target.method && call.arguments.length < target.parameters.length ? 1 : 0;
          given.forEach((name, index) => {
            const parameter = other.parameters[index + shift];
            if (!name || !parameter) return;
            if (!other.given.has(parameter)) other.given.set(parameter, new Set());
            add(other.given.get(parameter), name.startsWith('parameter ') ? fact.given.get(name.slice(10)) ?? [] : [name]);
          });
          if (inDetached(fact, call.start)) continue;
          add(fact.taken, other.taken);
          if (guard) add(fact.returned, other.returned);
        }
        if (inDetached(fact, call.start)) continue;
        const named = given.filter((name) => name && !name.startsWith('parameter '));
        add(fact.taken, named);
        if (guard && (!call.targets.length || call.targets.some(returnsGuard))) add(fact.returned, named);
      }
    }
  }

  const pairs = [];
  for (const [fn, fact] of facts) {
    const known = (name) => (name.startsWith('parameter ') ? [...(fact.given.get(name.slice(10)) ?? [])] : [name]);
    const events = [...fact.own];
    for (const call of fact.calls) {
      const given = call.arguments.map((argument) => handed(fact, argument)).filter(Boolean);
      const taken = [...new Set([...given, ...call.targets.flatMap((target) => [...facts.get(target).taken])])];
      const guard = call.targets.length ? call.targets.some(returnsGuard) : given.length > 0;
      const held = guard ? [...new Set([...given, ...call.targets.flatMap((target) => [...facts.get(target).returned])])] : [];
      if (taken.length || held.length) events.push({ start: call.start, end: call.end, locks: held, takes: taken, waits: true, guard: held.length > 0, via: call.name });
    }
    const report = (held, taken, event) => {
      for (const h of known(held)) {
        for (const t of known(taken)) pairs.push({ held: h, taken: t, name: fn.name, file: fn.file, at: event.start, via: event.via });
      }
    };
    const regions = [[fn.body, fn.end], ...fact.detached];
    regions.forEach(([start, end], index) => {
      const inside = events.filter((event) => start < event.start && event.start < end
        && (index ? inDetached(fact, event.start)?.[0] === start : !inDetached(fact, event.start)));
      walk(fn.file.code, start, end, inside, report);
    });
  }

  const unresolved = [];
  for (const [fn, fact] of facts) {
    const { code } = fn.file;
    for (const match of code.slice(fn.body, fn.end).matchAll(reference)) {
      const at = fn.body + match.index;
      const asArgument = fact.calls.some((call) => call.open < at && at < call.end && call.arguments.some((argument) => handed(fact, argument) === match[1]));
      const asAlias = [...fact.aliases.values()].includes(match[1]) && /\blet\s+\w+[^;]*=\s*$/.test(code.slice(fn.body, at));
      if (!asArgument && !asAlias) unresolved.push({ lock: match[1], name: fn.name, file: fn.file, at });
    }
  }
  return { pairs, unresolved };
}

/** How long the guard an event yields lives: 'bound' to a name, a 'temporary', or 'until' an offset. */
function lifetime(code, statement, event) {
  let at = event.end;
  let result = true;
  for (;;) {
    at += code.slice(at).search(/\S|$/);
    const rest = code.slice(at, at + 200);
    if (rest[0] === '?') { at += 1; result = false; continue; }
    if (/^\.\s*await\b/.test(rest)) { at += rest.match(/^\.\s*await/)[0].length; continue; }
    const step = rest.match(KEEPS_RESULT) ?? rest.match(YIELDS_GUARD);
    if (!step) break;
    if (YIELDS_GUARD.test(rest)) result = false;
    at = closing(code, at + step[0].length - 1);
  }
  const rest = code.slice(at, at + 200);
  const consumed = result && rest.match(CONSUMES_RESULT);
  if (consumed) return { until: closing(code, at + consumed[0].length - 1) };
  const before = code.slice(statement, event.start);
  const target = before.match(/^\s*(?:let\s+(?:mut\s+)?(?:(?:Ok|Some)\s*\(\s*(?:mut\s+)?)?(\w+)\s*\)?\s*(?::[^=]+)?|(\w+)\s*)=(?!=)\s*(match\s+)?(?!\*)[\w.:<>\s&]*(?:\(\s*\)[\w.:<>\s]*)*$/);
  const name = target?.[1] ?? target?.[2];
  if (!name || name === '_') return {};
  if (!target[3]) return /^(;|else\b)/.test(rest) ? { bound: name } : {};
  // `let guard = match lock() { Ok(guard) => guard, ... };` hands the guard on.
  const arms = rest[0] === '{' ? code.slice(at, closing(code, at)) : '';
  return /\b(?:Ok|Some)\s*\(\s*(?:mut\s+)?(\w+)\s*\)\s*=>\s*(?:\{\s*)?\1\s*[,}]/.test(arms) ? { boundLater: name } : {};
}

/** Runs through one body in order, keeping the guards alive at each point. */
function walk(code, start, end, events, report) {
  let held = [];
  const blocks = [{ statement: start + 1, parens: 0, match: false }];
  const top = () => blocks.at(-1);
  const endStatement = (at) => {
    held = held.filter((guard) => guard.depth < blocks.length || guard.bound || guard.boundLater);
    for (const guard of held) if (guard.boundLater && guard.depth === blocks.length) [guard.bound, guard.boundLater] = [guard.boundLater, null];
    top().statement = at;
  };
  const marks = [...code.slice(start + 1, end - 1).matchAll(ENDS_GUARD)].map((match) => ({ at: start + 1 + match.index, mark: match[0], dropped: match[1] ?? match[2] }));
  const steps = [...marks, ...events.map((event) => ({ at: event.end - 0.5, event }))].sort((a, b) => a.at - b.at);
  for (const { at, mark, dropped, event } of steps) {
    held = held.filter((guard) => !guard.until || at < guard.until);
    if (event) {
      const alive = held.filter((guard) => !guard.dropped);
      if (event.waits) for (const taken of event.takes ?? event.locks) for (const guard of alive) for (const lock of guard.locks) report(lock, taken, event);
      if (event.guard) held.push({ locks: event.locks, depth: blocks.length, ...lifetime(code, top().statement, event) });
    } else if (dropped) {
      for (const guard of held) if (guard.bound === dropped) guard.dropped = blocks.length;
    } else if (mark === '(' || mark === '[') top().parens += 1;
    else if (mark === ')' || mark === ']') top().parens -= 1;
    else if (mark === '{') {
      const head = code.slice(top().statement, at);
      // An `if` or `while` condition drops its temporaries before the block; `if let` does not.
      if (/\b(?:if|while)\b(?![^]*\b(?:let|match)\b)/.test(head)) {
        held = held.filter((guard) => guard.depth < blocks.length || guard.bound || guard.boundLater);
      }
      blocks.push({ statement: at + 1, parens: 0, match: /\bmatch\b[^{}]*$/.test(head) });
    } else if (mark === '}') {
      const leaves = /\b(?:return|break|continue)\b[^;{}]*;?\s*$/.test(code.slice(Math.max(start, at - 300), at));
      held = held.filter((guard) => guard.depth < blocks.length);
      // A guard dropped only on a path that leaves is still held after that path's block.
      for (const guard of held) if (guard.dropped === blocks.length) guard.dropped = leaves ? 0 : blocks.length - 1;
      blocks.pop();
      const head = code.slice(top().statement, at);
      const next = code.slice(at + 1, at + 80).trimStart();
      const compound = /^\s*(?:'\w+\s*:\s*)?(?:if|match|for|while|loop|unsafe|\{)/.test(head);
      if (!top().parens && !/^(?:else\b|[.?])/.test(next) && (top().match || compound)) endStatement(at + 1);
    } else if (mark === ';' && !top().parens) endStatement(at + 1);
    else if ((mark === ',' || mark === '=>') && top().match && !top().parens) endStatement(at + mark.length);
  }
}
