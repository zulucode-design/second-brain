// Checks a pull request's text: PR_BODY holds it and HEAD_SHA the commit it proposes.
const { PR_BODY: body = '', HEAD_SHA: head = '' } = process.env;
const problems = [];

if (!/^[0-9a-f]{40}$/.test(head)) problems.push('HEAD_SHA must be the full id of the head commit.');
const reviewed = [...body.matchAll(/^\W*Final review:\W*([0-9a-f]{7,40})\b/gim)].map((match) => match[1].toLowerCase());
if (!reviewed.length) problems.push('The text has no "Final review: <sha>" line. Name the commit the last review covered.');
else if (!reviewed.some((sha) => head.startsWith(sha))) problems.push(`The final review covers ${reviewed.join(', ')}, and the head is ${head}. Review the head and move the line.`);

// GitHub closes the issue whatever the sentence says, so the keyword may only open a line of its own.
const CLOSES = /\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b:?\s+(?:(?:[\w.-]+\/[\w.-]+)?#|GH-|https?:\/\/\S+\/(?:issues|pull)\/)\d+/gi;
for (const { 0: phrase, index } of body.matchAll(CLOSES)) {
  const [line, above = ''] = body.slice(0, index).split(/\r?\n/).reverse();
  const item = /^\s*(?:[-*+]|\d+[.)])\s/;
  const opens = !/\w/.test(line.replace(item, '').replace(CLOSES, '').replace(/\band\b/gi, ''));
  const goesOn = /\w/.test(above.replace(CLOSES, '')) && !item.test(line) && !/^\s*#/.test(above);
  if (!opens || goesOn) problems.push(`"${phrase}" closes the issue whatever the sentence around it says. Put it on a line of its own to close it, or write "Part of #N".`);
}

for (const problem of problems) console.error(problem);
if (!problems.length) console.log(`The final review covers the head ${head}.`);
process.exitCode = problems.length ? 1 : 0;
