// The list of known mistakes: the check that nothing in it is lost, and the guide made from it.
import { bannedPaths, closing, mask, rustFiles, splitArguments } from './source.mjs';

export const FORMS = 'docs/agents/defects/forms.json';
export const CHECKLIST = 'docs/agents/defect-checklist.md';
const words = (text) => text.split(/\s+/).filter(Boolean).length;

/** The rules of this tree and the forms each one claims to block. A rule that only warns blocks nothing. */
function claims(files) {
  return new Map([...files].flatMap(([path, text]) => {
    const rule = path.match(/^scripts\/guard\/rules\/([^/]+)\.mjs$/)?.[1];
    if (!rule || /^\s*warning: true/m.test(text)) return [];
    return [[rule, [...(text.match(/^\s*forms: \[([^\]]*)\]/m)?.[1] ?? '').matchAll(/'([^']+)'/g)].map((match) => match[1])]];
  }));
}

/** The parts between the commas of `code` from one offset to another, each as [start, end]. */
function partsOf(code, start, end) {
  let at = start;
  return splitArguments(code.slice(start, end)).map((part) => {
    const from = at + (part.search(/\S/) + 1 || 1) - 1;
    at += part.length + 1;
    return [from, from + part.trim().length];
  }).filter(([from, to]) => to > from);
}

/** The names of the tests in a script that run somewhere. A condition that skips a test skips it only there. */
function testNames(path, text) {
  const code = mask(path, text);
  const calls = [...code.matchAll(/(?<![\w$])(test|it|describe|suite)(\.\w+)?\s*\(/g)].map((match) => {
    const open = match.index + match[0].length - 1;
    const end = closing(code, open);
    const parts = partsOf(code, open + 1, end - 1);
    const [first, second] = parts;
    const skips = second && code[second[0]] === '{' && partsOf(code, second[0] + 1, second[1] - 1).some(([from, to]) => {
      const key = text.slice(from, to).match(/^(['"]?)(?:skip|todo)\1\s*:\s*/);
      if (!key) return false;
      const value = text.slice(from + key[0].length, to);
      // Without a name in it the value is the same everywhere.
      const fixed = !/[\w$]/.test(code.slice(from + key[0].length, to).replace(/\b(?:true|false|null|undefined|\d+)\b/g, ''));
      return fixed && !/^(?:false|null|undefined|0|''|""|``)$/.test(value);
    });
    const body = parts.length > 1 && /^(?:async\s*)?(?:function\s*\w*\s*)?\(?\s*\w*\s*\)?\s*(?:=>)?\s*\{\s*(?:return\s+)?\w+\.(?:skip|todo)\(/.test(code.slice(...parts.at(-1)));
    return { kind: match[1], start: match.index, end, never: /^\.(?:skip|todo)$/.test(match[2]) || skips || body, name: parts.length > 1 && text.slice(...first).match(/^(['"`])([^]*)\1$/)?.[2] };
  });
  return calls.filter(({ kind, name, start }) => kind === 'test' && name && !calls.some((outer) => outer.never && outer.start <= start && start < outer.end)).map(({ name }) => name);
}

/** What is wrong with the list, as sentences. */
export function checkForms(files, base) {
  const problems = [];
  if (!files.has(FORMS)) return base.has(FORMS) || files.has('scripts/guard.mjs') ? [`${FORMS} is missing`] : [];
  const { kinds, forms } = JSON.parse(files.get(FORMS));
  const byId = new Map(forms.map((form) => [form.id, form]));
  const kindIds = new Set(kinds.map(({ id }) => id));
  if (byId.size < forms.length) problems.push(`an id is listed twice: ${forms.map(({ id }) => id).filter((id, index, all) => all.indexOf(id) !== index).join(', ')}`);

  const before = base.has(FORMS) ? JSON.parse(base.get(FORMS)) : { kinds: [], forms: [] };
  for (const { id } of before.kinds) if (!kindIds.has(id)) problems.push(`the kind ${id} is gone. Keep every id`);
  for (const old of before.forms) {
    const form = byId.get(old.id);
    if (!form) problems.push(`${old.id} is gone. Keep the entry; use merged_into when another one covers it`);
    else for (const count of ['count', 'p1']) if (form[count] < old[count]) problems.push(`${old.id}: ${count} fell from ${old[count]} to ${form[count]}`);
  }

  const workflows = [...files].filter(([path]) => path.startsWith('.github/workflows/')).map(([, text]) => text).join('\n');
  const bans = new Set(bannedPaths(files));
  // Only a test that runs counts: not one in a comment or a text, and not a skipped one.
  const tests = new Set([
    ...[...files].filter(([path]) => /^tests\/.*\.mjs$/.test(path)).flatMap(([path, text]) => testNames(path, text))
      // `${platform}: it holds` runs once per platform, so its fixed part is the name to cite.
      .flatMap((name) => name.replace(/\\(.)/g, '$1').split(/\$\{[^}]*\}/).map((part) => part.replace(/^[:\s]+/, ''))),
    ...rustFiles(files).flatMap(({ tests: code }) => [...code.matchAll(/((?:#\[[^\]]*\]\s*)+)(?:async )?fn (\w+)/g)])
      .filter(([, attributes]) => /#\[(?:tokio::)?test\b/.test(attributes) && !/#\[ignore\b/.test(attributes)).map((match) => match[2]),
  ]);
  const claimed = claims(files);
  for (const [rule, ids] of claimed) {
    for (const id of ids) if (!byId.get(id)?.block?.by?.includes(`guard:${rule}`)) problems.push(`${id}: the rule ${rule} says it blocks this form, and the list does not name guard:${rule}`);
  }
  const exists = {
    guard: (name, id) => claimed.get(name)?.includes(id),
    test: (name) => tests.has(name),
    ci: (name) => new RegExp(`^  ${name}:`, 'm').test(workflows),
    clippy: (name) => bans.has(name),
  };
  for (const form of forms) {
    const complain = (what) => problems.push(`${form.id}: ${what}`);
    if (!kindIds.has(form.id.split('/')[0])) complain('its kind is not listed');
    if (!(form.count >= form.p1 && form.p1 >= 0)) complain('count and p1 do not add up');
    try {
      new RegExp(form.signs);
    } catch {
      complain('signs is not a regular expression');
    }
    if (form.merged_into) {
      if (!byId.has(form.merged_into)) complain(`merged into ${form.merged_into}, which does not exist`);
      continue;
    }
    const { state, by = [], left } = form.block ?? {};
    if (!['full', 'part', 'none'].includes(state)) complain('block.state must be full, part or none');
    for (const entry of by) {
      const [kind, name] = [entry.slice(0, entry.indexOf(':')), entry.slice(entry.indexOf(':') + 1)];
      if (kind === 'issue' ? !/^#\d+$/.test(name) : kind !== 'gate' && !exists[kind]?.(name, form.id)) complain(`"${entry}" ${kind === 'guard' && claimed.has(name) ? 'does not list this form' : 'does not exist'}`);
    }
    if (state === 'none' && !(left && by.some((entry) => entry.startsWith('gate:')))) complain('nothing blocks it, so it must say what is left and name a gate');
    if (state !== 'none' && !by.some((entry) => !entry.startsWith('gate:'))) complain('names no block');
    if (form.p1 > 0 && !by.some((entry) => !entry.startsWith('gate:'))) complain('had a P1 fault, so it needs a block or an open issue');
  }
  const length = words(files.get(CHECKLIST) ?? '');
  if (!length || length > 700) problems.push(`${CHECKLIST} has ${length} words; it must exist and stay within 700`);
  return problems;
}

const glob = (pattern) => new RegExp(`^${pattern.split(/(\*\*\/|\*\*|\*)/).map((part) => ({ '**/': '(?:.*/)?', '**': '.*', '*': '[^/]*' })[part] ?? part.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('')}$`);

const ruleOf = ({ id, title, rule, helper }) => `${title} (${id}). ${rule}${helper ? ` See ${helper}.` : ''}`;

/** One form: its rule, what blocks it and what still gets through. */
export function describe(files, id) {
  const form = JSON.parse(files.get(FORMS)).forms.find((entry) => entry.id === id);
  if (!form) throw new Error(`no form is called ${id}`);
  const { state, by = [], left } = form.block ?? {};
  if (form.merged_into) return `${ruleOf(form)}\nIt is part of ${form.merged_into}.`;
  return `${ruleOf(form)}\n${{ full: 'Blocked by', part: 'Blocked in part by', none: 'Not blocked; see' }[state]} ${by.join(', ')}.${left ? ` ${left}` : ''}`;
}

/** The forms that matter for some paths, worst first: with their rules up to `limit` words, then the rest by name. */
export function guide(files, paths, limit = 900) {
  const wanted = paths.flatMap((path) => {
    const folder = `${path.replace(/\/$/, '')}/`;
    const inside = [...files.keys()].filter((name) => name.startsWith(folder));
    return inside.length ? inside : [path];
  });
  // Signs are looked for in a file that exists. A new file gets every form its path calls for.
  const matches = ({ globs = [], signs }) => wanted.some((path) => globs.some((pattern) => glob(pattern).test(path))
    && (!signs || !files.has(path) || new RegExp(signs).test(files.get(path))));
  const forms = JSON.parse(files.get(FORMS)).forms.filter((form) => !form.merged_into && matches(form)).sort((a, b) => b.p1 - a.p1 || b.count - a.count);
  const lines = [`Past mistakes that fit these files, worst first (${forms.length}). Rules for all code: ${CHECKLIST}.`];
  let left = limit - words(lines[0]);
  let shown = 0;
  for (const form of forms) {
    const line = form.block.state === 'full' ? `- ${form.title} (${form.id}): a check blocks it.` : `- ${ruleOf(form)}`;
    left -= words(line);
    if (left < 0) break;
    lines.push(line);
    shown += 1;
  }
  if (shown < forms.length) {
    lines.push('These fit too. `pnpm guard --form <id>` prints the rule of one:', ...forms.slice(shown).map(({ id, title }) => `- ${id}: ${title}`));
  }
  return lines.join('\n');
}
