import { spawnSync } from "node:child_process";
import { useGtkStandIns } from "./no-gtk.mjs";

const windows = process.platform === "win32";
const args = ["test", "--manifest-path", "src-tauri/Cargo.toml"];
const env = { ...process.env };

if (windows) {
  // Tauri embeds this manifest in application binaries, but Cargo's generated
  // library test executable needs it supplied separately on Windows.
  args.push("--lib");
  env.HELIX_WINDOWS_TEST_MANIFEST = "1";
}

// `--lib` so that the stand-ins never link the application binary.
if (useGtkStandIns(env)) args.push("--lib");

// Forward optional Cargo test filters and harness flags. This keeps the Windows
// manifest setup as the single supported entry point for focused tests and
// explicitly ignored measurements too.
args.push(...process.argv.slice(2));

const result = spawnSync(windows ? "cargo.exe" : "cargo", args, {
  cwd: process.cwd(),
  env,
  stdio: "inherit",
});

if (result.error) {
  console.error(result.error.message);
  process.exit(1);
}

if (result.signal) {
  console.error(`cargo test terminated by ${result.signal}`);
  process.exit(1);
}

process.exit(result.status ?? 1);
