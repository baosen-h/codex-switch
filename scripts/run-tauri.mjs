import { spawnSync } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const rootDir = dirname(dirname(fileURLToPath(import.meta.url)));
const args = process.argv.slice(2);

if (args[0] === "build") {
  run(process.execPath, [getNpmCliPath(), "run", "build"]);
}

run(process.execPath, [join(rootDir, "node_modules", "@tauri-apps", "cli", "tauri.js"), ...args]);

function getNpmCliPath() {
  if (process.env.npm_execpath) return process.env.npm_execpath;
  return join(dirname(process.execPath), "node_modules", "npm", "bin", "npm-cli.js");
}

function run(command, commandArgs) {
  const result = spawnSync(command, commandArgs, {
    cwd: rootDir,
    shell: false,
    stdio: "inherit",
  });

  if (result.error) {
    throw result.error;
  }

  if (result.status !== 0) {
    process.exit(result.status ?? 1);
  }
}
