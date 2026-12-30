import { spawnSync } from "node:child_process";
import { useGtkStandIns } from "./no-gtk.mjs";

const manifest = ["--manifest-path", "src-tauri/Cargo.toml"];
const env = { ...process.env };
useGtkStandIns(env);

for (const args of [
  ["fmt", ...manifest, "--check"],
  ["clippy", ...manifest, "--all-targets", "--", "-D", "warnings"],
]) {
  const result = spawnSync("cargo", args, { env, stdio: "inherit" });
  if (result.error) console.error(result.error.message);
  if (result.status !== 0) process.exit(result.status ?? 1);
}
