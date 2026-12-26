#!/usr/bin/env node
// Drive the installed app's interactive performance probes for issue #88.
// The caller owns tauri-driver and sets SECOND_BRAIN_PERF_LOG in its environment.

import { remote } from 'webdriverio';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { switchToMainWindow } from './alpha-walkthrough.mjs';

/**
 * Opens a session on the app and leaves it on the main window, ready for the probes. A session
 * whose opening fails is deleted, as before. `connect` is replaced only in tests.
 */
export async function openApp(application, port, connect = remote) {
  const browser = await connect({
    hostname: '127.0.0.1', port, logLevel: 'warn', connectionRetryCount: 0,
    capabilities: { 'tauri:options': { application } },
  });
  try {
    // A session can start on the hidden quick-capture window, as seen on Windows (#265).
    await switchToMainWindow(browser);
    await browser.$('button[title^="Search"]').waitForDisplayed({ timeout: 60_000 });
    await browser.setWindowSize(1280, 860);
  } catch (error) {
    // The app or driver may be gone already, so the delete can fail too; this error is the cause.
    await browser.deleteSession().catch(() => {});
    throw error;
  }
  return browser;
}

// `args` and `connect` are replaced only in tests.
export async function main(args = process.argv.slice(2), connect = remote) {
  const [application, portText, platform, mode = 'all'] = args;
  if (!application || !portText || !['fedora', 'windows'].includes(platform) || !['all', 'editor-only', 'graph-only', 'search-only'].includes(mode)) {
    console.error('usage: perf-interactive.mjs <installed-executable> <driver-port> <fedora|windows> [all|editor-only|graph-only|search-only]');
    process.exit(2);
  }
  const browser = await openApp(application, Number(portText), connect);
  try {
    await probe(browser, platform, mode);
  } catch (error) {
    // A failed probe is the cause worth reporting, even when the delete after it fails too.
    await browser.deleteSession().catch(() => {});
    throw error;
  }
  // After a probe that passed, a failed delete is the first error, so it still fails the run.
  await browser.deleteSession();
}

async function probe(browser, platform, mode) {
  async function click(selector) {
    const element = await browser.$(selector);
    await element.waitForDisplayed({ timeout: 60_000 });
    await browser.execute((target) => target.click(), element);
  }

  // By its label, as alpha-walkthrough.mjs and ask-run.mjs find theirs, so a control added beside
  // it cannot change which one is pressed.
  async function clickLabelled(selector, label) {
    await browser.waitUntil(async () => browser.execute((wanted, text) => [...document.querySelectorAll(wanted)]
      .filter((element) => element.innerText.trim() === text).length === 1, selector, label), {
      timeout: 60_000, timeoutMsg: `no single ${selector} reading "${label}" appeared`,
    });
    await browser.execute((wanted, text) => [...document.querySelectorAll(wanted)]
      .find((element) => element.innerText.trim() === text).click(), selector, label);
  }

  if (mode === 'all' || mode === 'editor-only') {
    await click('button[title^="Search"]');
    await browser.execute(() => {
      const input = document.querySelector('input[placeholder="Search notes..."]');
      input.value = 'Perf long note';
      input.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await browser.waitUntil(async () => browser.execute(() => [...document.querySelectorAll('.result-title')]
      .some((element) => element.innerText.trim() === 'Perf long note')), {
      timeout: 60_000, timeoutMsg: 'fixture note was not found',
    });
    await browser.execute(() => [...document.querySelectorAll('.result-title')]
      .find((element) => element.innerText.trim() === 'Perf long note').closest('.result-item').click());
    await browser.waitUntil(async () => browser.execute(() => document.querySelector('.editor-title input')?.value === 'Perf long note'), {
      timeout: 30_000, timeoutMsg: 'fixture note did not open',
    });
    const words = await browser.execute(() => document.querySelector('.editor-content')?.innerText.trim().split(/\s+/).length);
    if (words < 5_000) throw new Error(`fixture note has only ${words} words`);
    await browser.pause(2000);

    const editor = await browser.$('.editor-content[contenteditable="true"]');
    await browser.execute((target) => target.focus(), editor);
    const before = await browser.execute(() => document.querySelector('.editor-content[contenteditable="true"]').innerText.length);
    if (platform === 'fedora') {
      const temporaryDirectory = mkdtempSync(join(tmpdir(), 'second-brain-perf-keys-'));
      const keyboard = join(temporaryDirectory, 'perf-key-input');
      try {
        execFileSync('cc', ['-O2', join(dirname(fileURLToPath(import.meta.url)), 'perf-key-input.c'), '-o', keyboard]);
        execFileSync(keyboard, [], { timeout: 30_000 });
      } finally {
        rmSync(temporaryDirectory, { recursive: true, force: true });
      }
    } else {
      for (let index = 0; index < 200; index += 1) {
        await editor.addValue('x');
        await browser.pause(50);
      }
    }
    const after = await browser.execute(() => document.querySelector('.editor-content[contenteditable="true"]').innerText.length);
    if (after !== before + 200) throw new Error(`editor kept ${after - before} of 200 inserted keys`);
    await browser.pause(1000);
    console.log(`editor: 200 keys on ${words}-word note`);
  }

  if (mode === 'all' || mode === 'graph-only') {
    for (let run = 1; run <= 5; run += 1) {
      await click('button[title="Graph View"]');
      await browser.waitUntil(async () => browser.execute(() => {
        const canvas = document.querySelector('.graph-panel canvas');
        return !!canvas?.width && !!canvas?.height && /\d/.test(document.querySelector('.graph-stats')?.innerText ?? '');
      }), { timeout: 60_000, timeoutMsg: 'graph did not draw' });
      await click('button.graph-close');
      console.log(`graph ${run}: drawn`);
    }
  }

  if (mode === 'all' || mode === 'search-only') {
    for (let run = 1; run <= 5; run += 1) {
      await click('button[title^="Search"]');
      await clickLabelled('.search-modes button', 'Semantic');
      await browser.execute(() => {
        const input = document.querySelector('input[placeholder="Search notes..."]');
        input.value = 'how to bake bread';
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
      await browser.waitUntil(async () => browser.execute(() => document.querySelectorAll('.result-title').length > 0), {
        timeout: 60_000, timeoutMsg: 'semantic search returned no results',
      });
      await browser.execute(() => document.querySelector('input[placeholder="Search notes..."]')
        .dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })));
      console.log(`semantic ${run}: results painted`);
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) await main();
