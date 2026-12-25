#!/usr/bin/env node
"use strict";

const { spawn } = require("child_process");
const path = require("path");
const fs = require("fs");
const { createHash } = require("crypto");
const pkg = require("../package.json");
const pins = require("../binary-checksums.json");

function resolveBinary() {
  const target = `${process.platform}-${process.arch}`;
  const name = `@commits-sh/turbotokens-${target}`;
  if (!Object.prototype.hasOwnProperty.call(pins, target)) {
    throw new Error(`no prebuilt binary for ${target}; build from source: https://github.com/commits-sh/turbotokens`);
  }

  // Resolve through Node (including pnpm and Yarn PnP), without loading any
  // code from the platform package or searching PATH for a different version.
  let manifest;
  try {
    manifest = require.resolve(`${name}/package.json`);
  } catch {
    throw new Error(`missing ${name}@${pkg.version}. Reinstall turbotokens with optional dependencies enabled and check your registry mirror.`);
  }
  const installed = JSON.parse(fs.readFileSync(manifest, "utf8"));
  if (installed.name !== name || installed.version !== pkg.version || pkg.optionalDependencies[name] !== pkg.version) {
    throw new Error(`expected ${name}@${pkg.version}. Reinstall turbotokens.`);
  }
  const filename = process.platform === "win32" ? "turbotokens.exe" : "turbotokens";
  const binary = path.join(path.dirname(manifest), filename);
  const digest = createHash("sha256").update(fs.readFileSync(binary)).digest("hex");
  if (digest !== pins[target]) throw new Error(`checksum mismatch for ${name}@${pkg.version}. Reinstall turbotokens.`);
  return binary;
}

let binary;
try {
  binary = resolveBinary();
} catch (error) {
  console.error(`turbotokens: ${error.message}`);
  console.error(`Native downloads: https://github.com/commits-sh/turbotokens/releases/tag/v${pkg.version}`);
  process.exit(1);
}
const child = spawn(binary, process.argv.slice(2), { stdio: "inherit" });
const handlers = new Map();
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  const handler = () => child.kill(signal);
  handlers.set(signal, handler);
  process.on(signal, handler);
}
child.on("error", (error) => {
  console.error(`turbotokens: ${error.message}`);
  process.exit(1);
});
child.on("exit", (status, signal) => {
  for (const [name, handler] of handlers) process.removeListener(name, handler);
  if (signal) process.kill(process.pid, signal);
  else process.exit(status === null ? 1 : status);
});
