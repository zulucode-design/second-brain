// The temporary checkout fix-proof works in, and the programs it runs there.
import { spawn, spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, rmdirSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { git } from '../guard/tree.mjs';

/** How the name of each folder of this tool starts. */
const PREFIX = 'second-brain-fix-proof-';
const WINDOWS = process.platform === 'win32';
let running;
let interrupted = false;
export const wasInterrupted = () => interrupted;
const endGroup = (child) => {
  try {
    process.kill(-child.pid, 'SIGKILL');
  } catch (error) {
    if (error.code !== 'ESRCH') throw error;
  }
};
/** Ends a child and its output, which a program that left its group may hold open. Once the child has ended, its PID may be that of another program. */
const stop = (child) => {
  const ended = child.exitCode !== null || child.signalCode !== null;
  if (!ended && WINDOWS) spawnSync('taskkill', ['/pid', String(child.pid), '/T', '/F']);
  else if (!ended) endGroup(child);
  for (const stream of [child.stdout, child.stderr]) stream.destroy();
};
// The run ends by itself once the child is gone, so that the checkout is removed on the usual way out.
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => {
  interrupted = true;
  if (running) stop(running);
});

/**
 * Runs a program to its end or to the limit in milliseconds, and leaves none of its processes behind. On Windows a
 * process that the program started and did not end survives a normal end, because nothing links the two any more.
 */
export async function run(command, args, { cwd, env, limit }) {
  if (interrupted) throw new Error('interrupted');
  // What still runs with a home beside this one is killed. For the user's own home that would be all they have open, and
  // for the folder of another run what that one started. So the folder must be of this tool and belong to this process.
  const folder = dirname(env.HOME);
  if (!basename(folder).startsWith(PREFIX) || !ownerOf(folder)?.startsWith(`owner-${process.pid}-`)) throw new Error(`${env.HOME} is no home of a checkout of this run`);
  const result = await new Promise((done, fail) => {
    const child = spawn(command, args, { cwd, env, detached: !WINDOWS, stdio: ['ignore', 'pipe', 'pipe'] });
    running = child;
    let timeout = false;
    // Kept apart, so that no message lands in the middle of a result.
    const texts = [child.stdout, child.stderr].map((stream) => {
      const chunks = [];
      stream.setEncoding('utf8').on('data', (text) => chunks.push(text));
      return chunks;
    });
    const timer = setTimeout(() => {
      timeout = true;
      stop(child);
    }, limit);
    child.on('error', (error) => { clearTimeout(timer); fail(new Error(`${command} did not start: ${error.message}`)); });
    // Before `close`, which waits for whoever still holds the output.
    if (!WINDOWS) child.on('exit', () => {
      try {
        endGroup(child);
        endLeftovers(folder);
      } catch (error) {
        fail(error);
      }
    });
    child.on('close', (code) => { clearTimeout(timer); done({ code, output: texts.map((chunks) => chunks.join('')).join('\n'), timeout }); });
  }).finally(() => { running = undefined; });
  if (interrupted) throw new Error('interrupted');
  return result;
}

/**
 * Ends what is still running with a home below `folder`, which belongs to this run alone. Only what was started for that
 * folder has such a home: a program that left the group of its test, and all of them after this tool was killed. Only Linux tells the home of a process.
 */
function endLeftovers(folder) {
  if (process.platform !== 'linux') return;
  const marks = ['HOME', 'TMPDIR'].map((name) => `${name}=${folder}/`);
  const isLeft = (pid) => {
    try {
      return readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0').some((value) => marks.some((mark) => value.startsWith(mark)));
    } catch {
      return false; // It has ended, or it belongs to another user.
    }
  };
  for (const deadline = Date.now() + 5_000; ; Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10)) {
    const left = readdirSync('/proc').filter((name) => /^\d+$/.test(name) && isLeft(name));
    if (!left.length) return;
    if (Date.now() > deadline) throw new Error(`what a test started does not end: process ${left.join(', ')}`);
    for (const pid of left) {
      try {
        process.kill(Number(pid), 'SIGKILL');
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
    }
  }
}

const alive = (pid) => {
  try {
    return process.kill(pid, 0);
  } catch (error) {
    return error.code !== 'ESRCH';
  }
};
/** The name of the file that says whose a folder is: `owner-<pid>-<uuid>`. */
const ownerOf = (folder) => {
  try {
    return readdirSync(folder).find((name) => name.startsWith('owner-'));
  } catch (error) {
    if (error.code === 'ENOENT') return undefined;
    throw error;
  }
};

/** The folders of the home that tests get, by the variable that leads there. */
export const HOME_FOLDERS = {
  APPDATA: 'AppData/Roaming', LOCALAPPDATA: 'AppData/Local', TEMP: 'tmp', TMP: 'tmp', TMPDIR: 'tmp', XDG_RUNTIME_DIR: 'run',
  XDG_CACHE_HOME: '.cache', XDG_CONFIG_HOME: '.config', XDG_DATA_HOME: '.local/share', XDG_STATE_HOME: '.local/state',
};

/** Opens the folders that a failed test left locked, since nothing in a locked folder can be deleted. */
function unlock(folder) {
  chmodSync(folder, 0o700);
  for (const entry of readdirSync(folder, { withFileTypes: true })) if (entry.isDirectory()) unlock(join(folder, entry.name));
}

/** Empties a folder of this tool, but for its owner's file, once nothing runs in it any more. */
function empty(folder) {
  endLeftovers(folder);
  // First the link alone, so that nothing below can reach the packages it leads to.
  try {
    unlinkSync(join(folder, 'tree', 'node_modules'));
  } catch (error) {
    if (!['ENOENT', 'ENOTDIR'].includes(error.code)) throw error;
  }
  for (const name of readdirSync(folder)) {
    if (name.startsWith('owner-')) continue;
    if (name.startsWith('home-')) unlock(join(folder, name));
    try {
      rmSync(join(folder, name), { recursive: true, force: true, maxRetries: 8 });
    } catch (error) {
      throw new Error(`a program that a test started still uses ${folder}, so end that program first: ${error.message}`, { cause: error });
    }
  }
}

/**
 * A folder of this run. Its path is one of a few that repeat, because cargo keeps separate build files for each
 * path. It shows up with its owner's file in it. A folder whose owner is gone was left by a run that was killed, and
 * renaming that file to one's own takes it over: only one run can do that, and nothing else is touched before.
 */
function claimFolder(id) {
  const base = join(realpathSync(tmpdir()), `${PREFIX}${id}`);
  const mine = `owner-${process.pid}-${randomUUID()}`;
  const fresh = mkdtempSync(`${base}-new-`);
  writeFileSync(join(fresh, mine), '');
  for (let slot = 0; slot < 50; slot += 1) {
    const folder = `${base}-${slot}`;
    try {
      renameSync(fresh, folder);
      return folder;
    } catch (error) {
      if (!['ENOTEMPTY', 'EEXIST', 'EPERM', 'EACCES'].includes(error.code)) throw error;
    }
    const owner = ownerOf(folder);
    if (!owner || alive(Number(owner.split('-')[1]))) continue;
    try {
      renameSync(join(folder, owner), join(folder, mine));
    } catch (error) {
      if (error.code === 'ENOENT') continue;
      throw error;
    }
    try {
      empty(folder);
    } catch {
      continue; // It stays ours, so a later run tries again once this one is gone.
    }
    rmSync(fresh, { recursive: true });
    return folder;
  }
  rmSync(fresh, { recursive: true });
  throw new Error(`no free folder at ${base}-*`);
}

export class Checkout {
  constructor(root, id) {
    this.root = root;
    this.folder = claimFolder(id);
    this.tree = join(this.folder, 'tree');
  }

  /**
   * Puts the files of a commit into the folder, beside an empty home. The home has a new name each time, so that a
   * program of an earlier test cannot write into it. The tree has not, because of cargo's build files. It uses an index
   * of its own and never the user's.
   */
  fill(sha) {
    empty(this.folder);
    mkdirSync(this.tree);
    this.home = mkdtempSync(join(this.folder, 'home-'));
    for (const name of Object.values(HOME_FOLDERS)) mkdirSync(join(this.home, name), { recursive: true, mode: 0o700 });
    const env = { ...process.env, GIT_INDEX_FILE: join(this.folder, 'index') };
    // As git holds them, without the line endings of this system, so that they compare with git's own copies.
    const own = ['-C', this.root, '-c', 'core.autocrlf=false', '-c', 'core.fsmonitor=false'];
    git([...own, 'read-tree', sha], undefined, env);
    git([...own, 'checkout-index', '--all', '--quiet', `--prefix=${this.tree.replaceAll('\\', '/')}/`], undefined, env);
    const packages = join(this.root, 'node_modules');
    // A junction needs no administrator on Windows. Elsewhere the type is ignored.
    if (existsSync(packages)) symlinkSync(realpathSync(packages), join(this.tree, 'node_modules'), 'junction');
  }

  remove() {
    empty(this.folder);
    unlinkSync(join(this.folder, ownerOf(this.folder)));
    try {
      rmdirSync(this.folder);
    } catch (error) {
      // Another run may have moved in the moment it was free.
      if (!['ENOTEMPTY', 'EEXIST', 'ENOENT'].includes(error.code)) throw error;
    }
  }
}
