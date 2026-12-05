/**
 * Builds the standalone Windows console CLI (`ember-cli.exe`) in release mode
 * and stages it into `src-tauri/resources/ember-cli.exe` so Tauri's NSIS
 * installer bundles it alongside `Ember.exe`.
 */

import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const tauriDir = join(root, "src-tauri");
const outDir = join(tauriDir, "resources");
const srcExe = join(tauriDir, "target", "release", "ember-cli.exe");
const dstExe = join(outDir, "ember-cli.exe");

console.log("[build-cli] Building ember-cli (release)...");
execFileSync("cargo", ["build", "--release", "-p", "ember-cli"], {
  cwd: tauriDir,
  stdio: "inherit",
});

mkdirSync(outDir, { recursive: true });
copyFileSync(srcExe, dstExe);
console.log(`[build-cli] Staged ${dstExe}`);
