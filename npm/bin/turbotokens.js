#!/usr/bin/env node
"use strict";

const { spawn } = require("child_process");
const path = require("path");
const fs = require("fs");
const os = require("os");
const { cachedBinary, verify } = require("./download");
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
  const filename = process.platform === "win32" ? "turbotokens.exe" : "turbotokens";
  let manifest;
  try {
    manifest = require.resolve(`${name}/package.json`);
  } catch (error) {
    if (error.code !== "MODULE_NOT_FOUND") throw error;
    return cachedBinary(target, filename);
  }
  const installed = JSON.parse(fs.readFileSync(manifest, "utf8"));
  if (installed.name !== name || installed.version !== pkg.version) {
    throw new Error(`expected ${name}@${pkg.version}. Reinstall turbotokens.`);
  }
  const binary = path.join(path.dirname(manifest), filename);
  verify(fs.readFileSync(binary), pins[target], `${name}@${pkg.version}`);
  return binary;
}

function fail(error) {
  const message = error.message.split(/[\r\n]/, 1)[0];
  console.error(`turbotokens: ${message}. Native downloads: https://github.com/commits-sh/turbotokens/releases/tag/v${pkg.version}`);
  process.exitCode = 1;
}

async function launch() {
  const binary = await resolveBinary();
  const child = spawn(binary, process.argv.slice(2), { stdio: "inherit" });
  const handlers = new Map();
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    const handler = () => child.kill(signal);
    handlers.set(signal, handler);
    process.on(signal, handler);
  }
  child.on("error", fail);
  child.on("exit", (status, signal) => {
    for (const [name, handler] of handlers) process.removeListener(name, handler);
    if (!signal) return process.exit(status === null ? 1 : status);
    // Node ignores some signals, such as SIGPIPE from `turbotokens | head`.
    process.exitCode = 128 + (os.constants.signals[signal] || 0);
    process.kill(process.pid, signal);
  });
}

launch().catch(fail);
