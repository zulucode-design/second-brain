// Stand-ins that let Clippy and the Rust tests run on a Linux machine without the GTK and
// WebKit development files (#295). They fake those libraries, so never use them to build the app.
import { spawnSync } from "node:child_process";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const standIns = fileURLToPath(new URL("no-gtk/", import.meta.url));

/** Points `env` at the stand-ins when GTK is missing, and says whether it did. */
export function useGtkStandIns(env) {
  if (process.platform !== "linux") return false;
  const probe = spawnSync(env.PKG_CONFIG || "pkg-config", ["--exists", "gtk+-3.0", "webkit2gtk-4.1"], { env });
  if (probe.status === 0) return false;

  const host = spawnSync("rustc", ["-vV"], { env, encoding: "utf8" }).stdout?.match(/^host: (.+)$/m)?.[1];
  if (!host) throw new Error("`rustc -vV` did not report a host target");

  env.PKG_CONFIG = join(standIns, "pkg-config");
  env[`CARGO_TARGET_${host.toUpperCase().replaceAll("-", "_")}_LINKER`] = join(standIns, "linker.mjs");
  // A separate target directory, so no build of the app can pick up anything made with stand-ins.
  env.CARGO_TARGET_DIR = resolve(env.CARGO_TARGET_DIR || "src-tauri/target", "no-gtk");
  console.log(
    `GTK/WebKit development files not found: using the stand-ins in ${standIns}\n` +
      `Code that calls GTK is not exercised. Build output: ${env.CARGO_TARGET_DIR}`,
  );
  return true;
}
