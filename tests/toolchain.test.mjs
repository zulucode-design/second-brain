import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");

test("every CI Rust install uses the version in rust-toolchain.toml", () => {
  const channel = read("rust-toolchain.toml").match(/^channel = "(.+)"$/m)[1];
  const installed = [...read(".github/workflows/verify.yml").matchAll(/dtolnay\/rust-toolchain@(\S+)/g)];
  assert.ok(installed.length > 0);
  for (const [, version] of installed) assert.equal(version, channel);
});
