// Which AppState lock is taken while another is held, read from the source.
// It follows named callees, helpers that return a guard and mutexes passed by reference. It works out
// how long a guard lives from Rust's rules for `let`, temporaries, `match` and `if let`.
// It follows no branch and no value: where it cannot tell, a guard counts as held and a future as a hit.
//
// It does not see a lock that a trait object, a macro, a `Drop` or a function handed on by name takes, one inside
// another type or taken out of the state by a pattern, one taken by a thread that this one waits for or by a method LOCK_CALLS does not name, a
// named guard moved out of its block, or a poisoned lock's error behind a type alias whose name does not end in Result.

import { callFinder, canonical, closing, lineAt, maskRust, rustFiles, rustFunctions, splitArguments } from './source.mjs';

export const STATE = 'src-tauri/src/state.rs';
const LOCK_CALLS = 'lock|try_lock|blocking_lock|read|write|try_read|try_write';
const KEEPS_RESULT = /^\.(ok|ok_or|ok_or_else|map_err|inspect|inspect_err|as_deref|as_deref_mut|as_ref|as_mut|filter|or|or_else)\(/;
const YIELDS_GUARD = /^\.(unwrap|expect|unwrap_or|unwrap_or_else|unwrap_unchecked)\(/;
const CONSUMES_RESULT = /^\.(and_then|map|map_or|map_or_else|is_ok_and|is_some_and)\(/;
// Of a result, these give back nothing that could hold a guard.
const DROPS_RESULT = /^\.is_\w+\(/;
// After these the error of a poisoned lock, which holds the guard too, is gone. `map_err` may keep it in what it makes.
const DROPS_ERROR = /^(?:\?|\.(?:ok|unwrap|unwrap_or|unwrap_or_else|unwrap_or_default|expect|map_or|map_or_else|is_\w+)\b)/;
// The marks a walk stops at.
const MARKS = /=>|[()[\]{};,]|\bdrop\((\w+)\)(?=;)/g;
const GUARD_TYPE = /\b\w*Guard\b|\b\w*Lease\b|\bDeref(?:Mut)?\b/;

/** AppState's fields: the name, the line, and whether the type shows a lock. */
export function stateFields(text = '') {
  const { code, from } = canonical(maskRust(STATE, text), true);
  const start = code.search(/\bstruct AppState\{/);
  if (start < 0) return [];
  const body = code.slice(start, closing(code, code.indexOf('{', start)) - 1);
  const names = [...body.matchAll(/(?<=[{,\]])(?:pub(?:\([^)]*\))? ?)?(\w+):(?!:)/g)];
  return names.map((match, index) => {
    const type = body.slice(match.index + match[0].length, names[index + 1]?.index).replace(/,(?:#\[[^\]]*\])*$/, '');
    return { name: match[1], line: lineAt(text, from[start + match.index]), lock: /\b(?:Mutex|RwLock)</.test(type), atomic: /^(?:[\w:]+::)?Atomic\w+$/.test(type) };
  });
}
export const stateLocks = (text) => stateFields(text).filter(({ lock }) => lock).map(({ name }) => name);

/** Every place one lock is taken while another is held: { held, taken, name, file, at, via }. */
export function lockPairs(files, locks) {
  if (!locks.length) return { pairs: [], unresolved: [] };
  const field = locks.join('|');
  const functions = rustFunctions(files);
  const callsOf = callFinder(functions);
  const guardTypes = new Set(rustFiles(files).flatMap(({ code }) => [...code.matchAll(/\b(?:struct (\w+)[^;{(]*[{(][^;}]*?|type (\w+)[^;=]*=[^;]*)Guard</g)].map((match) => match[1] ?? match[2])));
  const guards = new Set(functions.filter(({ returns }) => GUARD_TYPE.test(returns) || [...returns.matchAll(/\w+/g)].some(([type]) => guardTypes.has(type))));
  const returnsGuard = (fn) => guards.has(fn);
  const direct = new RegExp(`\\.(${field})\\.(${LOCK_CALLS})\\(\\)`, 'g');
  const reference = new RegExp(`&(?:mut )?[\\w.:<>()]*?\\.(${field})\\b(?! ?[.(\\w])`, 'g');
  const passed = new RegExp(`^&(?:mut )?[\\w.:<>()]*\\.(${field})$`);

  const facts = new Map(functions.map((fn) => {
    const { code } = fn.file;
    const parameters = fn.parameters.map((parameter) => (/&[^,]*\b(?:Mutex|RwLock)</.test(parameter) ? parameter.match(/^(\w+):/)?.[1] : undefined));
    const body = code.slice(fn.body, fn.end);
    const aliases = new Map([...body.matchAll(new RegExp(`\\blet (\\w+)(?::[^=;]+)?=&[\\w.:<>()]*?\\.(${field});`, 'g'))].map((match) => [match[1], match[2]]));
    // A closure or a future handed to another task, or kept for a later event, does not run under these guards.
    const calls = callsOf(fn);
    const detached = [...body.matchAll(/\b(?:spawn|on_\w+)\(/g)].flatMap((match) => {
      let at = fn.body + match.index + match[0].length;
      return splitArguments(code.slice(at, closing(code, at - 1) - 1)).flatMap((argument) => {
        const [from, to] = [at, (at += argument.length + 1)];
        const future = calls.some((call) => call.end === from + argument.length && call.targets.some((target) => target.async));
        return /^(?:async\b|move\b|\|)/.test(argument) || future ? [[from - 1, to]] : [];
      });
    });
    // A parameter that the function calls: what the closure given for it takes, is taken there.
    const names = fn.parameters.map((parameter) => parameter.match(/^(\w+):/)?.[1]);
    const callbacks = names.map((name) => (name && new RegExp(`(?<![.:\\w])${name}\\(`).test(body) ? name : undefined));
    return [fn, { parameters, callbacks, aliases, detached, calls, given: new Map(), taken: new Set(), returned: new Set() }];
  }));

  // What an argument hands over: a lock by name, or this function's own mutex parameter.
  const handed = (fact, argument) => {
    const name = argument.match(passed)?.[1];
    const local = argument.replace(/^&/, '');
    return name ?? fact.aliases.get(local) ?? (fact.parameters.includes(local) ? `parameter ${local}` : undefined);
  };
  const receiverLocks = (fn, fact) => {
    const { code } = fn.file;
    const found = [];
    for (const match of code.slice(fn.body, fn.end).matchAll(direct)) {
      found.push({ start: fn.body + match.index, end: fn.body + match.index + match[0].length, locks: [match[1]], waits: !match[2].startsWith('try'), guard: true });
    }
    for (const local of [...fact.parameters.filter(Boolean), ...fact.aliases.keys()]) {
      for (const match of code.slice(fn.body, fn.end).matchAll(new RegExp(`(?<![.\\w])${local}\\.(${LOCK_CALLS})\\(\\)`, 'g'))) {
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
          let from = call.open + 1;
          call.arguments.forEach((argument, index) => {
            const [start, end] = [from, (from += argument.length + 1)];
            const callback = other.callbacks[index + shift];
            if (!callback || !/^(?:move ?)?\|/.test(argument)) return;
            if (!other.given.has(callback)) other.given.set(callback, new Set());
            const inside = ({ start: at }) => start <= at && at < end;
            add(other.given.get(callback), [...fact.own.filter((one) => one.waits && inside(one)).flatMap(({ locks: names }) => names), ...fact.calls.filter(inside).flatMap(({ targets }) => targets.flatMap((one) => [...facts.get(one).taken]))]
              .flatMap((name) => (name.startsWith('parameter ') ? [...fact.given.get(name.slice(10)) ?? []] : [name])));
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
    const { code } = fn.file;
    const events = [...fact.own];
    for (const call of fact.calls) {
      if (fact.callbacks.includes(call.name) && !/[.:]/.test(code[call.start - 1] + code[call.start])) events.push({ start: call.start, end: call.end, takes: [`parameter ${call.name}`], waits: true, via: call.name });
      const given = call.arguments.map((argument) => handed(fact, argument)).filter(Boolean);
      const taken = [...new Set([...given, ...call.targets.flatMap((target) => [...facts.get(target).taken])])];
      const guard = call.targets.length ? call.targets.some(returnsGuard) : given.length > 0;
      const held = guard ? [...new Set([...given, ...call.targets.flatMap((target) => [...facts.get(target).returned])])] : [];
      if (taken.length || held.length) events.push({ start: call.start, end: call.end, locks: held, takes: taken, waits: true, guard: held.length > 0, via: call.name, result: !call.targets.length || call.targets.some(({ returns }) => /\b(?:\w*Result|Option)\b/.test(returns)), poison: call.targets.some(({ returns }) => /Result\b/.test(returns) && !failsWithText(returns)) });
    }
    // A closure or an async block kept under a name may run wherever the name stands.
    for (const match of code.slice(fn.body, fn.end).matchAll(/\blet (\w+)[^=;]*=(?=(?:async|move)\b|\|)/g)) {
      const at = fn.body + match.index + match[0].length;
      let end = at;
      while (end < fn.end && code[end] !== ';') end = /[([{]/.test(code[end]) ? closing(code, end) : end + 1;
      const takes = [...new Set(events.filter((event) => event.waits && at < event.start && event.start < end && !inDetached(fact, event.start)).flatMap((event) => event.takes ?? event.locks))];
      if (takes.length) events.push(...[...code.slice(end, fn.end).matchAll(new RegExp(`\\b${match[1]}\\b`, 'g'))].map(({ index }) => ({ start: end + index, end: end + index + 1, takes, waits: true, via: match[1] })));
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

  // The functions that wait for a lock, whichever it is: their own, a callee's or one passed to them.
  const waiting = new Set();
  for (let size = -1; size !== waiting.size; ) {
    size = waiting.size;
    for (const [fn, fact] of facts) {
      if ([...fact.own.filter(({ waits }) => waits), ...fact.calls.filter(({ targets }) => targets.some((target) => waiting.has(target)))].some(({ start }) => !inDetached(fact, start))) waiting.add(fn);
    }
  }

  const unresolved = [];
  for (const [fn, fact] of facts) {
    const { code } = fn.file;
    for (const match of code.slice(fn.body, fn.end).matchAll(reference)) {
      const at = fn.body + match.index;
      const asArgument = fact.calls.some((call) => call.open < at && at < call.end && call.arguments.some((argument) => handed(fact, argument) === match[1]));
      const asAlias = [...fact.aliases.values()].includes(match[1]) && /\blet \w+[^;]*=$/.test(code.slice(fn.body, at));
      if (!asArgument && !asAlias) unresolved.push({ key: match[1], text: `${fn.name} hands on &${match[1]} in a way this scan cannot follow`, file: fn.file, at });
    }
    // An async function takes its locks where its future is awaited, so that must be where it is called.
    for (const call of fact.calls) {
      if (!call.targets.some((target) => target.async && waiting.has(target))) continue;
      const given = /\b(?:spawn|block_on)\((?:[^()]*,)?[\w:.]*$/.test(code.slice(fn.body, call.start)) && /[,)]/.test(code[call.end]);
      if (given || /^\.await\b/.test(code.slice(call.end, call.end + 8))) continue;
      unresolved.push({ key: call.name, text: `${fn.name} keeps the future of ${call.name}(), which takes a lock wherever it is awaited. Await it where it is made`, file: fn.file, at: call.start });
    }
  }
  return { pairs, unresolved };
}

/** Whether code reads through a name only, so that nothing it makes can hold what the name stands for. */
const onlyReads = (name, code) => !new RegExp(`(?<![*&.\\w])\\b${name}\\b(?![.[])`).test(code);

/** Whether the error of the outermost `Result` is text. An alias or another type of result may hold a guard in its error. */
const failsWithText = (returns) => /^(?:String|&'static str)$/.test(splitArguments(returns.match(/^->(?:(?:std|core)::result::)?Result<([^]*)>$/)?.[1] ?? '', true)[1] ?? '');

/** Whether all that code does with a lock's error is to make text of it. Anything else may keep the guard in it. */
const onlyText = (name, code) => !new RegExp(`\\b${name}\\b(?!\\.to_string\\(\\))`).test(code);

/** Whether the step at this offset leaves nothing of a lock's error: it takes the result apart, or makes text of the error. */
function dropsError(code, at) {
  const rest = code.slice(at, at + 200);
  if (DROPS_ERROR.test(rest)) return true;
  if (!rest.startsWith('.map_err(')) return false;
  const [, name, inner] = code.slice(at, closing(code, at + 8)).match(/^\.map_err\((?:move ?)?\|(\w+)[^|]*\|([^]*)$/) ?? [];
  return name !== undefined && onlyText(name, inner);
}

/** How long the guard an event yields lives: 'bound' to a name, a 'temporary', or 'until' an offset. */
function lifetime(code, statement, event) {
  let at = event.end;
  // What a helper returns may be the guard itself.
  let result = event.result ?? true;
  let poison = event.poison ?? true;
  for (;;) {
    const rest = code.slice(at, at + 200);
    if (rest[0] === '?') { at += 1; result = false; continue; }
    if (/^\.await\b/.test(rest)) { at += '.await'.length; if (!event.via) result = false; continue; }
    const step = rest.match(KEEPS_RESULT) ?? rest.match(YIELDS_GUARD);
    if (!step) break;
    if (YIELDS_GUARD.test(rest)) result = false;
    const from = at;
    at = closing(code, at + step[0].length - 1);
    if (dropsError(code, from)) poison = false;
  }
  const rest = code.slice(at, at + 200);
  const before = code.slice(statement, event.start);
  const target = before.match(/^(?:let (?:(?:Ok|Some)\()?(\w+)\)?(?::[^=]+)?|(\w+))=(?!=)(match\b ?)?(?!\*)[\w.:<> &]*(?:\(\)[\w.:<> ]*)*$/);
  const name = target?.[1] ?? target?.[2];
  const consumed = result && rest.match(CONSUMES_RESULT);
  if (consumed) {
    const until = closing(code, at + consumed[0].length - 1);
    if (poison && /^\.(?:map|and_then)\(/.test(rest) && name && name !== '_' && !dropsError(code, until)) return { bound: name };
    const [, given, inner] = code.slice(at, until).match(/\|(\w+)[^|]*\|([^]*)$/) ?? [];
    return (given && onlyReads(given, inner)) || /^\.is_/.test(rest) ? { until } : { bound: '(moved)', depth: 1 };
  }
  if (name === '_') return {};
  if (!name) {
    // A guard that is only read through ends with its statement. One that goes into a call, a pattern, a
    // struct or a result lives nobody knows how long, so it counts as held to the end.
    const lead = before.replace(/[\w.:<> ]*(?:\(\)[\w.:<> ]*)*$/, '');
    const read = /^[.[{]/.test(rest) || /^[&*]/.test(lead.slice(-1)) || (!lead && rest[0] === ';');
    const extended = /^let\b[^=]*=&/.test(lead);
    return read && !extended ? {} : { bound: '(moved)', depth: 1 };
  }
  // A step this scan does not know may keep the guard in what it makes, as `err` and `into_iter` do.
  if (result && rest[0] === '.' && !DROPS_RESULT.test(rest)) return target[3] ? { boundLater: name } : { bound: name };
  // `let part = &lock().part;` keeps the guard as long as the name.
  if (!target[3]) return /^(;|else\b)/.test(rest) || /=&/.test(before) ? { bound: name } : {};
  // `let guard = match lock() { Ok(guard) => guard, ... };` hands the guard on.
  const arms = rest[0] === '{' ? code.slice(at, closing(code, at)) : '';
  const [, given, inner] = arms.match(/\b(?:Ok|Some)\((\w+)\)=>([^]*)/) ?? [];
  const [, failed, answer] = (poison && arms.match(/\bErr\((\w+)\)=>([^]*)/)) || [];
  return (given && !onlyReads(given, inner)) || (failed && !onlyText(failed, answer)) ? { boundLater: name } : {};
}

/** Code without what stands inside its brackets. */
const outside = (code) => {
  const flat = code.replace(/\([^()[\]{}]+\)|\[[^()[\]{}]+\]|\{[^()[\]{}]+\}/g, (part) => part[0] + part.at(-1)).replace(/(?<=[([{])(?:\(\)|\[\]|\{\})+(?=[)\]}])/g, '');
  return flat === code ? code : outside(flat);
};

/** Whether the brace after this text opens the body of an `if` or `while` whose condition drops its temporaries. */
function endsCondition(head) {
  const condition = outside(head).match(/\b(?:if|while)\b((?:(?!\b(?:if|while)\b)[^])*)$/)?.[1];
  // `if let` keeps them. After an operator or `unsafe` the brace opens a value inside the condition.
  return Boolean(condition) && !/\b(?:let|match)\b|(?:[=!&|<>+\-*/%,(]|\b(?:unsafe|async|move|else|loop|return))$/.test(condition);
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
  const marks = [...code.slice(start + 1, end - 1).matchAll(MARKS)].map((match) => ({ at: start + 1 + match.index, mark: match[0], dropped: match[1] }));
  const steps = [...marks, ...events.map((event) => ({ at: event.end - 0.5, event }))].sort((a, b) => a.at - b.at);
  for (const { at, mark, dropped, event } of steps) {
    held = held.filter((guard) => !guard.until || at < guard.until);
    if (event) {
      if (event.waits) for (const taken of event.takes ?? event.locks) for (const guard of held.filter((some) => !some.dropped)) for (const lock of guard.locks) report(lock, taken, event);
      if (event.guard) held.push({ locks: event.locks, depth: blocks.length, from: event.end, ...lifetime(code, top().statement, event) });
    } else if (dropped) {
      // Only a statement of its own is sure to run for the rest of its block. After that block the guard
      // counts as held again, unless it was the block that took the lock. Once the name is bound again, by a
      // `let`, a loop, a pattern or a closure, the drop may be of something else.
      const alone = !top().parens && top().statement === at;
      const again = new RegExp(`\\b(?:let|for)\\b[^=;{]*\\b${dropped}\\b|\\|[^|;{}]*\\b${dropped}\\b[^|;{}]*\\||\\b${dropped}\\b[^;{}]*=>`);
      if (alone) for (const guard of held) if (guard.bound === dropped && !again.test(code.slice(guard.from, at))) guard.dropped ??= blocks.length;
    } else if (mark === '(' || mark === '[') top().parens += 1;
    else if (mark === ')' || mark === ']') top().parens -= 1;
    else if (mark === '{') {
      const head = code.slice(top().statement, at);
      if (!top().parens && endsCondition(head)) {
        held = held.filter((guard) => guard.depth < blocks.length || guard.bound || guard.boundLater);
      }
      blocks.push({ statement: at + 1, parens: 0, match: /\bmatch\b[^{}]*$/.test(head), runsLater: /(?:\|(?:->[^{}|]*)?|\basync(?: move)?)$/.test(head) });
    } else if (mark === '}') {
      const next = code.slice(at + 1, at + 6);
      // What the last expression of a block makes lives as long as the statement around the block.
      if (!top().runsLater && !next.startsWith('else')) for (const guard of held) if (guard.depth === blocks.length && !guard.bound && !guard.boundLater) guard.depth -= 1;
      held = held.filter((guard) => guard.depth < blocks.length);
      for (const guard of held) if (guard.dropped === blocks.length) delete guard.dropped;
      blocks.pop();
      const head = code.slice(top().statement, at);
      const compound = /^(?:'\w+:)?(?:if|match|for|while|loop|unsafe|\{)/.test(head);
      if (!top().parens && !/^(?:else\b|as\b|[.?{=<>+/%]|&&|\|\|)/.test(next) && (top().match || compound)) endStatement(at + 1);
    } else if (mark === ';' && !top().parens) endStatement(at + 1);
    else if ((mark === ',' || mark === '=>') && top().match && !top().parens) endStatement(at + mark.length);
  }
}
