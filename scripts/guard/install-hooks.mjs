// Points git at .githooks. Never fails: an install must work from an archive and without git.
import { spawnSync } from 'node:child_process';

const git = (...args) => spawnSync('git', args, { encoding: 'utf8' });
const inside = git('rev-parse', '--show-prefix');
// A prefix means that this folder only sits inside somebody else's repository.
if (process.env.CI || inside.status !== 0 || inside.stdout.trim()) console.log('Git hooks not set: CI, or not the root of a git checkout.');
else if (git('config', 'core.hooksPath', '.githooks').status !== 0) console.log('Git hooks not set: git refused to change its settings.');
