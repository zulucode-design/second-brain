// #265: the app declares a hidden quick-capture window beside `main` on Windows and on Fedora, and
// a WebDriver session on Windows was seen to start on it. So every script that drives the app moves
// its session to the window labelled `main` first, on both platforms.
import assert from 'node:assert/strict';
import test from 'node:test';
import vm from 'node:vm';

const { MAIN_WINDOW, switchToMainWindow } = await import(new URL('../scripts/alpha-walkthrough.mjs', import.meta.url));
const harness = await import(new URL('../scripts/alpha-harness.mjs', import.meta.url));
const perf = await import(new URL('../scripts/perf-interactive.mjs', import.meta.url));
const askRun = await import(new URL('../scripts/ask-run.mjs', import.meta.url));

const APP_URL = 'http://tauri.localhost/';
const CAPTURE_URL = 'http://tauri.localhost/capture';

const loaded = (handle, label, url) => ({ handle, label, url });
// What the issue saw in 9 of 20 launches: the window exists, its page has not loaded.
const blank = (handle) => ({ handle, label: null, url: 'about:blank' });

function noSuchWindow() {
  const error = new Error('no such window: target window already closed\nfrom unknown error: web view not found');
  error.name = 'no such window';
  return error;
}

// The page as the helper's script sees it. webdriverio sends the function's source to the page,
// so it runs here in a fresh context, where a closed-over variable would not exist. Both loaded
// pages share the title, and both are "visible" as measured on Windows, so neither can pick the
// window.
function runInPage(target, script, args) {
  const document = { title: target.url === 'about:blank' ? '' : 'Second Brain', visibilityState: 'visible' };
  const window = {
    document,
    location: { href: target.url },
    __TAURI_INTERNALS__: target.label
      ? { metadata: { currentWindow: { label: target.label }, currentWebview: { windowLabel: target.label, label: target.label } } }
      : undefined,
  };
  return vm.runInNewContext(`(${script.toString()}).apply(null, args)`, { window, document, args });
}

/**
 * A plain fake of the WebdriverIO browser object. `passes` holds the windows each
 * getWindowHandles call finds, the last list repeating. A window with `closesOn: 'switch'` or
 * `'read'` is listed but has gone by then. An element of the main window shows only there, and
 * never when its selector is in `missing`. `deleteError`, when set, is what deleteSession rejects
 * with, as when the app or driver has died.
 */
function fakeBrowser(passes, { start = passes[0][0]?.handle ?? null, handlesError = null, missing = [], deleteError = null } = {}) {
  const calls = [];
  let pass = -1;
  let windows = [];
  const browser = {
    calls,
    current: start,
    get passes() {
      return pass + 1;
    },
    async getWindowHandles() {
      calls.push(['getWindowHandles']);
      if (handlesError) throw handlesError;
      pass += 1;
      windows = passes[Math.min(pass, passes.length - 1)];
      return windows.map((window) => window.handle);
    },
    async switchToWindow(handle) {
      calls.push(['switchToWindow', handle]);
      const target = windows.find((window) => window.handle === handle);
      if (!target || target.closesOn === 'switch') throw noSuchWindow();
      browser.current = handle;
    },
    async execute(script, ...args) {
      calls.push(['execute', browser.current]);
      const target = windows.find((window) => window.handle === browser.current);
      if (!target || target.closesOn === 'read') throw noSuchWindow();
      return runInPage(target, script, args);
    },
    async setWindowSize(width, height) {
      calls.push(['setWindowSize', browser.current, width, height]);
    },
    $(selector) {
      const on = browser.current;
      calls.push(['$', on, selector]);
      return {
        async waitForDisplayed(options) {
          calls.push(['waitForDisplayed', on, selector, options]);
          const target = windows.find((window) => window.handle === on);
          if (target?.label !== MAIN_WINDOW || missing.includes(selector)) {
            throw new Error(`element ("${selector}") still not displayed after ${options?.timeout}ms`);
          }
        },
      };
    },
    async deleteSession() {
      calls.push(['deleteSession']);
      if (deleteError) throw deleteError;
    },
  };
  return browser;
}

// Fails the test if the helper reaches for anything but the three commands it may use.
const HELPER_COMMANDS = new Set(['getWindowHandles', 'switchToWindow', 'execute']);
function onlyWindowCommands(browser) {
  return new Proxy(browser, {
    get(target, property, receiver) {
      if (typeof property === 'string' && !HELPER_COMMANDS.has(property)) {
        throw new Error(`switchToMainWindow used browser.${property}`);
      }
      return Reflect.get(target, property, receiver);
    },
  });
}

const fast = { timeout: 5_000, interval: 1 };

test('a session that starts on the capture window ends on main', async () => {
  const browser = fakeBrowser([[loaded('capture-1', 'capture', CAPTURE_URL), loaded('main-1', 'main', APP_URL)]], { start: 'capture-1' });
  const found = await switchToMainWindow(onlyWindowCommands(browser), fast);
  assert.equal(browser.current, 'main-1');
  assert.deepEqual(found, { handle: 'main-1', url: APP_URL });
  assert.equal(browser.passes, 1);
});

test('pages that have not loaded count as not yet, until their labels appear', async () => {
  const browser = fakeBrowser([
    [blank('a'), blank('b')],
    // Loaded, but Tauri's internals not there yet: still no label.
    [blank('a'), loaded('b', null, APP_URL)],
    [loaded('a', 'capture', CAPTURE_URL), loaded('b', 'main', APP_URL)],
  ], { start: 'a' });
  await switchToMainWindow(onlyWindowCommands(browser), fast);
  assert.equal(browser.current, 'b');
  assert.equal(browser.passes, 3);
});

test('a session that lists only the main window finds it on the first read', async () => {
  const browser = fakeBrowser([[loaded('only', 'main', APP_URL)]]);
  await switchToMainWindow(onlyWindowCommands(browser), fast);
  assert.equal(browser.current, 'only');
  assert.deepEqual(browser.calls, [['getWindowHandles'], ['switchToWindow', 'only'], ['execute', 'only']]);
});

test('a window that goes away while it is read counts as not yet', async () => {
  const browser = fakeBrowser([
    [
      { ...loaded('gone-before-switch', 'capture', CAPTURE_URL), closesOn: 'switch' },
      { ...loaded('gone-before-read', 'capture', CAPTURE_URL), closesOn: 'read' },
      loaded('capture-1', 'capture', CAPTURE_URL),
    ],
    [loaded('capture-1', 'capture', CAPTURE_URL), loaded('main-1', 'main', APP_URL)],
  ], { start: 'capture-1' });
  await switchToMainWindow(onlyWindowCommands(browser), fast);
  assert.equal(browser.current, 'main-1');
  assert.equal(browser.passes, 2);
});

test('with no main window the error names each window of the last pass', async () => {
  const browser = fakeBrowser([
    [loaded('earlier', 'earlier-window', 'http://tauri.localhost/earlier')],
    [
      loaded('capture-1', 'capture', CAPTURE_URL),
      blank('blank-1'),
      { ...loaded('gone-1', 'capture', CAPTURE_URL), closesOn: 'switch' },
    ],
  ], { start: 'capture-1' });
  const started = Date.now();
  await assert.rejects(switchToMainWindow(onlyWindowCommands(browser), { timeout: 200, interval: 5 }), (error) => {
    assert.match(error.message, /^no window labelled "main" turned up within 200 ms; windows in the last pass: /);
    const listed = JSON.parse(error.message.slice(error.message.indexOf('[')));
    assert.deepEqual(listed, [
      { handle: 'capture-1', label: 'capture', url: CAPTURE_URL },
      { handle: 'blank-1', label: null, url: 'about:blank' },
      { handle: 'gone-1', label: null, url: null, error: 'no such window: target window already closed' },
    ]);
    return true;
  });
  assert.ok(Date.now() - started < 2_000, 'the caller-set timeout bounds the wait');
  assert.ok(browser.passes >= 2);
});

test('with no window at all the error says none', async () => {
  const browser = fakeBrowser([[]], { start: null });
  await assert.rejects(switchToMainWindow(onlyWindowCommands(browser), { timeout: 0, interval: 1 }), {
    message: 'no window labelled "main" turned up within 0 ms; windows in the last pass: none',
  });
  assert.equal(browser.passes, 1);
});

test('a handle listing that fails is the session failing, thrown at once', async () => {
  const browser = fakeBrowser([[]], { handlesError: new Error('invalid session id') });
  const started = Date.now();
  await assert.rejects(switchToMainWindow(onlyWindowCommands(browser)), { message: 'invalid session id' });
  assert.ok(Date.now() - started < 2_000, 'not waited out for 60 s');
});

// The call sites: each opens its session through a fake that starts on the capture window before
// either page has loaded, as in the issue's launches, and must resize and look for its first
// element only once the session is on main.
const launchPasses = () => [
  [blank('capture-1'), blank('main-1')],
  [loaded('capture-1', 'capture', CAPTURE_URL), loaded('main-1', 'main', APP_URL)],
];

function connectTo(browser) {
  const opened = [];
  const connect = async (options) => {
    opened.push(options);
    return browser;
  };
  return { opened, connect };
}

const sessionOptions = (port, application) => ({
  hostname: '127.0.0.1', port, logLevel: 'warn', connectionRetryCount: 0,
  capabilities: { 'tauri:options': { application } },
});

// Every resize and element lookup happened on main, and the first came after the switch to it.
function assertOnMainBeforeUse(browser, uses) {
  const used = browser.calls.filter(([command]) => ['setWindowSize', '$', 'waitForDisplayed'].includes(command));
  assert.deepEqual(used.map(([command]) => command), uses);
  for (const call of used) assert.equal(call[1], 'main-1', `${call[0]} ran on ${call[1]}`);
  const firstUse = browser.calls.findIndex(([command]) => ['setWindowSize', '$'].includes(command));
  const lastSwitch = browser.calls.slice(0, firstUse).findLast(([command]) => command === 'switchToWindow');
  assert.deepEqual(lastSwitch, ['switchToWindow', 'main-1'], 'the session moved to main before it was resized or searched');
}

test('alpha-harness openApp moves every gate session to main before it resizes or waits', async () => {
  for (const readySelector of [undefined, '.error']) {
    const browser = fakeBrowser(launchPasses(), { start: 'capture-1' });
    const { opened, connect } = connectTo(browser);
    const application = 'D:\\app\\second-brain.exe';
    const result = await harness.openApp(4444, application, readySelector, connect);
    assert.equal(result, browser);
    assert.deepEqual(opened, [sessionOptions(4444, application)], 'session options stay');
    assertOnMainBeforeUse(browser, ['setWindowSize', '$', 'waitForDisplayed']);
    const selector = readySelector ?? 'button=New Note';
    assert.deepEqual(browser.calls.find(([command]) => command === 'setWindowSize'), ['setWindowSize', 'main-1', 1280, 860]);
    assert.deepEqual(browser.calls.find(([command]) => command === 'waitForDisplayed'), ['waitForDisplayed', 'main-1', selector, { timeout: 60_000 }]);
  }
});

test('perf-interactive moves its session to main before it waits or resizes', async () => {
  const browser = fakeBrowser(launchPasses(), { start: 'capture-1' });
  const { opened, connect } = connectTo(browser);
  const result = await perf.openApp('/usr/bin/second-brain', 4444, connect);
  assert.equal(result, browser);
  assert.deepEqual(opened, [sessionOptions(4444, '/usr/bin/second-brain')], 'session options stay');
  // The script waits for its ready element first and resizes after, as it always has.
  assertOnMainBeforeUse(browser, ['$', 'waitForDisplayed', 'setWindowSize']);
  assert.deepEqual(browser.calls.find(([command]) => command === 'waitForDisplayed'), ['waitForDisplayed', 'main-1', 'button[title^="Search"]', { timeout: 60_000 }]);
  assert.ok(!browser.calls.some(([command]) => command === 'deleteSession'));
});

test('ask-run moves its session to main before it resizes or waits', async () => {
  const browser = fakeBrowser(launchPasses(), { start: 'capture-1' });
  const { opened, connect } = connectTo(browser);
  const result = await askRun.openApp('/usr/bin/second-brain', connect);
  assert.equal(result, browser);
  assert.deepEqual(opened, [sessionOptions(4444, '/usr/bin/second-brain')], 'session options stay');
  assertOnMainBeforeUse(browser, ['setWindowSize', '$', 'waitForDisplayed']);
  assert.deepEqual(browser.calls.find(([command]) => command === 'waitForDisplayed'), ['waitForDisplayed', 'main-1', 'button=New Note', { timeout: 60_000 }]);
  assert.ok(!browser.calls.some(([command]) => command === 'deleteSession'));
});

test('perf-interactive and ask-run still delete a session whose opening fails', async () => {
  for (const open of [
    (connect) => perf.openApp('/usr/bin/second-brain', 4444, connect),
    (connect) => askRun.openApp('/usr/bin/second-brain', connect),
  ]) {
    const browser = fakeBrowser([[]], { handlesError: new Error('invalid session id') });
    await assert.rejects(open(connectTo(browser).connect), { message: 'invalid session id' });
    assert.deepEqual(browser.calls, [['getWindowHandles'], ['deleteSession']]);
  }
});

// The app or driver is gone, so deleting the session fails too. That failure must not be the one
// reported in place of what went wrong first.
const deadDriver = () => new Error('WebDriverError: Request failed with error code ECONNREFUSED');

test('a failed delete does not replace the error that ended the opening', async () => {
  for (const open of [
    (connect) => perf.openApp('/usr/bin/second-brain', 4444, connect),
    (connect) => askRun.openApp('/usr/bin/second-brain', connect),
  ]) {
    const browser = fakeBrowser([[]], { handlesError: new Error('invalid session id'), deleteError: deadDriver() });
    await assert.rejects(open(connectTo(browser).connect), { message: 'invalid session id' });
    assert.deepEqual(browser.calls, [['getWindowHandles'], ['deleteSession']]);
  }
});

test('perf-interactive reports a failed probe, not the failed delete after it', async () => {
  const graph = 'button[title="Graph View"]';
  const browser = fakeBrowser(launchPasses(), { start: 'capture-1', missing: [graph], deleteError: deadDriver() });
  await assert.rejects(
    perf.main(['/usr/bin/second-brain', '4444', 'fedora', 'graph-only'], connectTo(browser).connect),
    { message: `element ("${graph}") still not displayed after 60000ms` },
  );
  assert.deepEqual(browser.calls.at(-1), ['deleteSession'], 'the session is still deleted');
});
