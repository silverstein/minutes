#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const [major, minor] = process.versions.node.split(".").map(Number);
if (major < 22 || (major === 22 && minor < 6)) {
  process.stderr.write(
    `minutes-tui requires Node.js >= 22.6 (Node 24+ recommended). Found Node ${process.versions.node}.\n`,
  );
  process.exit(1);
}

const binDir = dirname(fileURLToPath(import.meta.url));
const entry = resolve(binDir, "../src/cockpit.ts");
const nodeFlags = major >= 24 ? [] : ["--experimental-strip-types"];

const result = spawnSync(
  process.execPath,
  [...nodeFlags, entry, ...process.argv.slice(2)],
  { stdio: "inherit" },
);

if (result.error) {
  process.stderr.write(`minutes-tui: ${result.error.message}\n`);
  process.exit(1);
}
process.exit(result.status ?? 0);
