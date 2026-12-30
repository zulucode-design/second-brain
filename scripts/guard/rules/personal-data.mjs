import { lineAt } from '../source.mjs';

// Nothing marks a text as personal, so this lists the shapes that were committed before. The names of
// people and of machines pass.
const NOBODY = String.raw`(?!(?:user|username|you|me|name|u|someone|runner|runneradmin|verifier|example|public|default|shared|linuxbrew)\b)`;
const PATTERNS = [
  ['a home path with a user name', new RegExp(String.raw`(?:/home/|/Users/|\b[A-Za-z]:(?:\\+|/)Users(?:\\+|/))${NOBODY}[A-Za-z][\w.-]*`, 'gi')],
  ['an e-mail address', /(?<![\w./@-])(?!(?:git|noreply|no-reply)@)[\w.%+-]+@(?!(?:[\w-]+\.)*(?:example\.(?:com|org|net)|example|test|invalid|noreply\.github\.com)\b)(?:[A-Za-z][\w-]*\.)+[A-Za-z]{2,}\b(?!\.?[/(])/g],
  // 100.64.0.0/10 is where Tailscale puts machines. Its two ends serve as plain samples of the range.
  ['a private address or host name', /\b100\.(?:6[5-9]|[7-9]\d|1[01]\d|12[0-6])\.\d{1,3}\.\d{1,3}\b|\b[\w-]+(?:\.[\w-]+)*\.(?:ts\.net|home\.arpa|lan)\b/g],
];

export default {
  forms: ['security/personal-data-in-commits', 'security/secret-or-internal-id-in-output'],
  say: 'Write a placeholder instead: /home/user, C:\\Users\\user, someone@example.com, 100.64.0.1. This repository is public.',
  // Lock files and licences carry the addresses of other people's packages.
  scan: (files) => [...files].filter(([path]) => !/(?:^|\/)(?:pnpm-lock\.yaml|Cargo\.lock|flake\.lock|LICENSE.*)$|^tests\/fixtures\/guard\//.test(path)).flatMap(([path, text]) => PATTERNS.flatMap(([what, pattern]) =>
    [...text.matchAll(pattern)].map((match) => ({ path, line: lineAt(text, match.index), key: match[0].toLowerCase(), text: `${what}: ${match[0]}` })))),
};
