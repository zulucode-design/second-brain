// Checks a pull request's text: PR_BODY holds it and HEAD_SHA the commit it proposes.
const { PR_BODY: body = '', HEAD_SHA: head = '' } = process.env;
const problems = [];

if (!/^[0-9a-f]{40}$/.test(head)) problems.push('HEAD_SHA must be the full id of the head commit.');
const reviewed = [...body.matchAll(/^\W*Final review:\W*([0-9a-f]{7,40})\b/gim)].map((match) => match[1].toLowerCase());
if (!reviewed.length) problems.push('The text has no "Final review: <sha>" line. Name the commit the last review covered.');
else if (!reviewed.some((sha) => head.startsWith(sha))) problems.push(`The final review covers ${reviewed.join(', ')}, and the head is ${head}. Review the head and move the line.`);

// GitHub closes the issue whatever stands in front of the keyword.
const negated = /\b(?:not|never|without|cannot|\w+n['’]t|no longer)\b[^.\n]{0,40}?\b(?:close[sd]?|closing|fix(?:e[sd])?|resolve[sd]?)\b:?\s+(?:[\w.-]+\/[\w.-]+)?#\d+/gi;
for (const [phrase] of body.matchAll(negated)) problems.push(`"${phrase}" still closes the issue. Write "Part of #N" instead.`);

for (const problem of problems) console.error(problem);
if (!problems.length) console.log(`The final review covers the head ${head}.`);
process.exitCode = problems.length ? 1 : 0;
