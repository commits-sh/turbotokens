#!/usr/bin/env node
// Download the matching release asset and verify it before extraction.
"use strict";

const { execFileSync } = require("child_process");
const { createHash } = require("crypto");
const fs = require("fs");
const https = require("https");
const os = require("os");
const path = require("path");
const { pipeline } = require("stream");
const { promisify } = require("util");
const pkg = require("./package.json");
const checksums = require("./checksums.json");
const REPO = "commits-sh/turbotokens";

const platforms = { darwin: "macos", linux: "linux", win32: "windows" };
const platform = platforms[process.platform];
const arch = process.arch;
const extension = process.platform === "win32" ? "zip" : "tar.gz";
const asset = `turbotokens-${platform}-${arch}.${extension}`;

function download(url, destination, redirects = 5) {
  return new Promise((resolve, reject) => {
    const request = https.get(url, (response) => {
      if (response.statusCode >= 300 && response.statusCode < 400 && response.headers.location) {
        response.resume();
        if (!redirects) return reject(new Error("too many download redirects"));
        let next;
        try { next = new URL(response.headers.location, url); }
        catch { return reject(new Error("invalid download redirect")); }
        if (next.protocol !== "https:") return reject(new Error("download redirect must use HTTPS"));
        download(next, destination, redirects - 1).then(resolve, reject);
        return;
      }
      if (response.statusCode !== 200) {
        response.resume();
        const error = new Error(`download failed: HTTP ${response.statusCode}`);
        error.statusCode = response.statusCode;
        return reject(error);
      }
      promisify(pipeline)(response, fs.createWriteStream(destination)).then(resolve, reject);
    });
    request.setTimeout(30000, () => {
      const error = new Error("download timed out");
      error.code = "ETIMEDOUT";
      request.destroy(error);
    });
    request.on("error", reject);
  });
}

async function downloadRelease(url, temporary) {
  // Start each retry at the original release URL so expired redirects and
  // partially written archives are never reused.
  const temporaryErrors = new Set(["ETIMEDOUT", "ECONNRESET", "EAI_AGAIN", "ERR_STREAM_PREMATURE_CLOSE"]);
  const temporaryStatuses = new Set([408, 500, 502, 503, 504]);
  for (let attempt = 1; ; attempt++) {
    const archive = path.join(temporary, `${attempt}-${asset}`);
    try {
      await download(url, archive);
      return archive;
    } catch (error) {
      if (attempt >= 3 || !(temporaryErrors.has(error.code) || temporaryStatuses.has(error.statusCode))) {
        throw error;
      }
      console.warn(`turbotokens: retrying download (attempt ${attempt + 1} of 3)`);
      await new Promise(resolve => setTimeout(resolve, 500 * attempt));
    }
  }
}

async function install() {
  if (!platform || !["arm64", "x64"].includes(arch) || !checksums[asset]) {
    throw new Error(`no prebuilt binary for ${process.platform}-${arch}; build from source: https://github.com/${REPO}`);
  }
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), "turbotokens-"));
  try {
    const url = `https://github.com/${REPO}/releases/download/v${pkg.version}/${asset}`;
    console.log(`turbotokens: downloading v${pkg.version} for ${platform}-${arch}`);
    const archive = await downloadRelease(url, temporary);
    const digest = createHash("sha256").update(fs.readFileSync(archive)).digest("hex");
    if (digest !== checksums[asset]) throw new Error(`checksum mismatch for ${asset}`);
    const binary = process.platform === "win32" ? "turbotokens.exe" : "turbotokens";
    const destination = path.join(__dirname, "vendor");
    fs.mkdirSync(destination, { recursive: true });
    // Git Bash may put GNU tar first on PATH; it treats C: as a remote host
    // and does not handle the Windows ZIP asset. Use Windows' native bsdtar.
    const nativeExtractor = process.platform === "win32"
      ? path.join(process.env.SystemRoot || process.env.WINDIR || "C:\\Windows", "System32", "tar.exe")
      : null;
    // Older or customized Windows systems may provide a compatible tar on PATH.
    const extractor = nativeExtractor && fs.existsSync(nativeExtractor) ? nativeExtractor : "tar";
    execFileSync(extractor, [extension === "zip" ? "-xf" : "-xzf", archive, "-C", temporary, binary], { stdio: "inherit" });
    if (process.platform !== "win32") fs.chmodSync(path.join(temporary, binary), 0o755);
    fs.copyFileSync(path.join(temporary, binary), path.join(destination, binary));
    console.log(`turbotokens: installed v${pkg.version}`);
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
}

install().catch((error) => {
  console.error(`turbotokens: ${error.message}`);
  process.exitCode = 1;
});
