// The temporary checkout fix-proof works in, and the programs it runs there.
import { spawn, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { git } from '../guard/tree.mjs';

const WINDOWS = process.platform === 'win32';
let running;
let interrupted = false;
export const wasInterrupted = () => interrupted;
const stop = (child) => {
  if (WINDOWS) spawnSync('taskkill', ['/pid', String(child.pid), '/T', '/F']);
  else {
    try {
      process.kill(-child.pid, 'SIGKILL');
    } catch (error) {
      if (error.code !== 'ESRCH') throw error;
    }
  }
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
    const timer = setTimeout(() => { timeout = true; stop(child); }, limit);
    child.on('error', (error) => { clearTimeout(timer); fail(new Error(`${command} did not start: ${error.message}`)); });
    // Before `close`, which waits for whoever still holds the output.
    if (!WINDOWS) child.on('exit', () => stop(child));
    child.on('close', (code) => { clearTimeout(timer); done({ code, output: texts.map((chunks) => chunks.join('')).join('\n'), timeout }); });
  }).finally(() => { running = undefined; });
  if (interrupted) throw new Error('interrupted');
  return result;
}

const alive = (pid) => {
  try {
    return process.kill(pid, 0);
  } catch (error) {
    return error.code !== 'ESRCH';
  }
};
const ownerOf = (folder) => {
  try {
    return Number(readFileSync(join(folder, 'owner'), 'utf8')) || undefined;
  } catch {
    return undefined;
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

function remove(folder) {
  // First the link alone, so that nothing below can reach the packages it leads to.
  const link = join(folder, 'tree', 'node_modules');
  try {
    unlinkSync(link);
  } catch (error) {
    if (!['ENOENT', 'ENOTDIR'].includes(error.code)) throw error;
  }
  if (existsSync(join(folder, 'home'))) unlock(join(folder, 'home'));
  rmSync(folder, { recursive: true, force: true, maxRetries: 5 });
}

/**
 * A folder of this run. Its path is one of a few that repeat, because cargo keeps separate build
 * files for each path. It shows up with its owner's pid in it, so a folder whose owner is gone was left by
 * a run that was killed.
 */
function claimFolder(id) {
  const base = join(realpathSync(tmpdir()), `second-brain-fix-proof-${id}`);
  const fresh = mkdtempSync(`${base}-new-`);
  writeFileSync(join(fresh, 'owner'), String(process.pid));
  const claim = (folder) => {
    try {
      renameSync(fresh, folder);
      return true;
    } catch (error) {
      if (!['ENOTEMPTY', 'EEXIST', 'EPERM', 'EACCES'].includes(error.code)) throw error;
      return false;
    }
  };
  for (let slot = 0; slot < 50; slot += 1) {
    const folder = `${base}-${slot}`;
    if (claim(folder)) return folder;
    const owner = ownerOf(folder);
    if (!owner || alive(owner)) continue;
    const dead = `${fresh}-dead`;
    try {
      renameSync(folder, dead);
    } catch {
      continue;
    }
    // Another run may have taken the folder over since its owner was read.
    if (ownerOf(dead) !== owner) renameSync(dead, folder);
    else {
      remove(dead);
      if (claim(folder)) return folder;
    }
  }
  remove(fresh);
  throw new Error(`no free folder at ${base}-*`);
}

export class Checkout {
  constructor(root, id) {
    this.root = root;
    this.folder = claimFolder(id);
    this.tree = join(this.folder, 'tree');
    this.home = join(this.folder, 'home');
  }

  /** Puts the files of a commit into the folder, beside an empty home. It uses an index of its own and never the user's. */
  fill(sha) {
    if (existsSync(this.tree)) {
      const old = join(this.folder, 'old');
      mkdirSync(old);
      renameSync(this.tree, join(old, 'tree'));
      renameSync(this.home, join(old, 'home'));
      remove(old);
    }
    mkdirSync(this.tree);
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
    remove(this.folder);
  }
}
