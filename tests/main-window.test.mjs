// #265: on Windows a WebDriver session can start on the hidden quick-capture window, so every
// script that drives the app moves its session to the window labelled `main` first.
import assert from 'node:assert/strict';
import test from 'node:test';
import vm from 'node:vm';

const { MAIN_WINDOW, switchToMainWindow } = await import(new URL('../scripts/alpha-walkthrough.mjs', import.meta.url));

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
// pages share the title and are "visible", as on Windows, so neither can pick the window.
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
 * `'read'` is listed but has gone by then. An element of the main window shows only there.
 */
function fakeBrowser(passes, { start = passes[0][0]?.handle ?? null, handlesError = null } = {}) {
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
          if (target?.label !== MAIN_WINDOW) throw new Error(`element ("${selector}") still not displayed after ${options?.timeout}ms`);
        },
      };
    },
    async deleteSession() {
      calls.push(['deleteSession']);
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

test('a lone main window, as on Fedora, is found on the first read', async () => {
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
