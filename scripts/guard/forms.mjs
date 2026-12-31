// The list of known mistakes: the check that nothing in it is lost, and the guide made from it.
import { bannedPaths, mask } from './source.mjs';

export const FORMS = 'docs/agents/defects/forms.json';
export const CHECKLIST = 'docs/agents/defect-checklist.md';
// What stops a mistake outside this script: a record of verify, a reviewer, the push hook, the proof that a fix has a test.
const GATES = new Set(['evidence', 'review', 'push', 'fix-proof']);
const words = (text) => text.split(/\s+/).filter(Boolean).length;

/** The rules of this tree and the forms each one claims to block. A rule that only warns blocks nothing. */
function claims(files) {
  return new Map([...files].flatMap(([path, text]) => {
    const rule = path.match(/^scripts\/guard\/rules\/([^/]+)\.mjs$/)?.[1];
    if (!rule || /^\s*warning: true/m.test(text)) return [];
    return [[rule, [...(text.match(/^\s*forms: \[([^\]]*)\]/m)?.[1] ?? '').matchAll(/'([^']+)'/g)].map((match) => match[1])]];
  }));
}

const TITLE = /\s*(?:'((?:\\.|[^'\\])*)'|"((?:\\.|[^"\\])*)"|`((?:\\.|[^`\\])*)`)/y;

/** The titles of the tests that a Node test file calls, as patterns: `${system}: it holds` stands for any system. */
const titles = (path, text) => [...mask(path, text).matchAll(/\b(?:test|it)(?:\.\w+)?\(/g)].flatMap((call) => {
  TITLE.lastIndex = call.index + call[0].length;
  const [, single, double, template] = TITLE.exec(text) ?? [];
  if ((single ?? double ?? template) === undefined) return [];
  const parts = template === undefined ? [single ?? double] : template.split(/\$\{[^}]*\}/);
  return [new RegExp(`^${parts.map((part) => part.replace(/\\(.)/g, '$1').replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('.+')}$`, 's')];
});

/** Whether the form, or the one it was merged into at the end, still stands in the guide. */
function stands(form, byId) {
  for (let steps = byId.size; steps && form?.merged_into !== undefined; steps -= 1) form = byId.get(form.merged_into);
  return form !== undefined && form.merged_into === undefined;
}

/**
 * What is wrong with the list, as sentences. `paths` names every file, also those that were not read.
 * `past` holds the list as each commit of the branch left it, so what one of them added cannot leave either.
 */
export function checkForms(files, base, paths, past = []) {
  const problems = [];
  if (!files.has(FORMS)) return base.has(FORMS) || past.length || files.has('scripts/guard.mjs') ? [`${FORMS} is missing`] : [];
  const { kinds, forms } = JSON.parse(files.get(FORMS));
  const byId = new Map(forms.map((form) => [form.id, form]));
  const kindIds = new Set(kinds.map(({ id }) => id));
  if (byId.size < forms.length) problems.push(`an id is listed twice: ${forms.map(({ id }) => id).filter((id, index, all) => all.indexOf(id) !== index).join(', ')}`);

  const before = { kinds: new Set(), forms: new Map() };
  for (const text of base.has(FORMS) ? [base.get(FORMS), ...past] : past) {
    const old = JSON.parse(text);
    for (const { id } of old.kinds) before.kinds.add(id);
    for (const { id, count, p1 } of old.forms) {
      const known = before.forms.get(id);
      before.forms.set(id, { id, count: Math.max(count, known?.count ?? 0), p1: Math.max(p1, known?.p1 ?? 0) });
    }
  }
  for (const id of before.kinds) if (!kindIds.has(id)) problems.push(`the kind ${id} is gone. Keep every id`);
  for (const old of before.forms.values()) {
    const form = byId.get(old.id);
    if (!form) problems.push(`${old.id} is gone. Keep the entry; use merged_into when another one covers it`);
    else for (const count of ['count', 'p1']) if (form[count] < old[count]) problems.push(`${old.id}: ${count} fell from ${old[count]} to ${form[count]}`);
  }

  const workflows = [...files].filter(([path]) => path.startsWith('.github/workflows/')).map(([, text]) => text).join('\n');
  const bans = new Set(bannedPaths(files));
  // Whether it runs and passes shows only when it runs: scripts/verify.mjs checks that. Here its file must hold it,
  // and a Node title only once, whatever its group, or one of the two could pass for the other.
  const test = (name) => {
    const [file, ...inside] = name.split(' > ');
    if (inside.length) return titles(file, files.get(file) ?? '').filter((title) => title.test(inside.at(-1))).length === 1;
    const parts = name.split('::');
    return parts.some((_, end) => {
      const [mod, rest] = [parts.slice(0, end).join('/'), parts.slice(end, -1)];
      return (mod ? [`${mod}.rs`, `${mod}/mod.rs`] : ['lib.rs', 'main.rs']).some((path) => {
        const code = mask(path, files.get(`src-tauri/src/${path}`) ?? '');
        return new RegExp(`\\bfn ${parts.at(-1)}\\b`).test(code) && rest.every((one) => new RegExp(`\\bmod ${one}\\b`).test(code));
      });
    });
  };
  const claimed = claims(files);
  for (const [rule, ids] of claimed) {
    for (const id of ids) if (!byId.get(id)?.block?.by?.includes(`guard:${rule}`)) problems.push(`${id}: the rule ${rule} says it blocks this form, and the list does not name guard:${rule}`);
  }
  const exists = {
    guard: (name, id) => claimed.get(name)?.includes(id),
    test,
    'test@windows': test,
    ci: (name) => new RegExp(`^  ${name}:`, 'm').test(workflows),
    clippy: (name) => bans.has(name),
    gate: (name) => GATES.has(name),
    issue: (name) => /^#\d+$/.test(name),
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
    if (form.merged_into !== undefined) {
      if (!stands(form, byId)) complain(`merged into ${form.merged_into}, which leads to no form that still stands, so its rule would be lost`);
      continue;
    }
    if (!form.title || !form.rule || !form.globs?.length) complain('it needs a title, a rule and the files it is for, or no guide shows it');
    else if (paths && !form.globs.some((pattern) => paths.some((path) => glob(pattern).test(path)))) complain(`no file fits ${form.globs.join(', ')}, so no guide shows it`);
    const { state, by = [], left } = form.block ?? {};
    if (!['full', 'part', 'none'].includes(state)) complain('block.state must be full, part or none');
    for (const entry of by) {
      const [kind, name] = [entry.slice(0, entry.indexOf(':')), entry.slice(entry.indexOf(':') + 1)];
      if (!exists[kind]?.(name, form.id)) complain(`"${entry}" ${kind === 'guard' && claimed.has(name) ? 'does not list this form' : 'does not exist, or its title stands twice in the file'}`);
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
  if (form.merged_into !== undefined) return `${ruleOf(form)}\nIt is part of ${form.merged_into}.`;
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
  const forms = JSON.parse(files.get(FORMS)).forms.filter((form) => form.merged_into === undefined && matches(form)).sort((a, b) => b.p1 - a.p1 || b.count - a.count);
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
