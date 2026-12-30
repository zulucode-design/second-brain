#!/usr/bin/env node
// Stand-in linker (see ../no-gtk.mjs): drops the GTK-family libraries, then defines each of
// their symbols that the link misses as a function that aborts.
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const gtkLibrary = /^-l(atk|cairo|dbus|gdk|gio|glib|gmodule|gobject|gtk|javascriptcoregtk|pango|pangocairo|soup|webkit2gtk)([-_.]|$)/;
// Only their prefixes, so that any other missing symbol still fails the link.
const missingSymbol = /undefined (?:reference to|symbol:) [`']?((?:atk|cairo|dbus|g|gdk|gtk|jsc|pango|soup|webkit)_\w+)/g;

const args = process.argv.slice(2).filter((arg) => !gtkLibrary.test(arg));
// lld stops at 20 errors unless told otherwise.
if (args.includes("-fuse-ld=lld")) args.push("-Wl,--error-limit=0");
const link = (extra) => spawnSync("cc", [...args, ...extra], { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });

let result = link([]);
const symbols = new Set([...(result.stderr ?? "").matchAll(missingSymbol)].map((match) => match[1]));
if (result.status !== 0 && symbols.size > 0) {
  const dir = mkdtempSync(join(tmpdir(), "no-gtk-"));
  try {
    const source = join(dir, "stubs.c");
    const object = join(dir, "stubs.o");
    const stubs = [...symbols].map(
      (name) => `void ${name}(void) { fputs("GTK stand-in called: ${name}\\n", stderr); abort(); }`,
    );
    writeFileSync(source, ["#include <stdio.h>", "#include <stdlib.h>", ...stubs, ""].join("\n"));
    result = spawnSync("cc", ["-c", "-w", "-fPIC", "-fno-builtin", "-o", object, source], { encoding: "utf8" });
    if (result.status === 0) result = link([object]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

process.stdout.write(result.stdout ?? "");
process.stderr.write(result.stderr ?? "");
if (result.error) console.error(result.error.message);
process.exit(result.status ?? 1);
