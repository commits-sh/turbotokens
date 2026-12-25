"use strict";

const { execFileSync } = require("child_process");
const { createHash } = require("crypto");
const fs = require("fs");
const https = require("https");
const os = require("os");
const path = require("path");
const { version } = require("../package.json");
const archives = require("../checksums.json");
const binaries = require("../binary-checksums.json");

const windows = process.platform === "win32";
const limit = 64 * 1024 * 1024;

function verify(bytes, pin, label) {
  if (createHash("sha256").update(bytes).digest("hex") !== pin) {
    throw new Error(`checksum mismatch for ${label}`);
  }
}

function download(url, redirects = 5) {
  return new Promise((resolve, reject) => {
    const request = https.get(url, response => {
      response.on("error", reject);
      const status = response.statusCode;
      if (status >= 300 && status < 400 && response.headers.location && redirects) {
        response.resume();
        let next;
        try { next = new URL(response.headers.location, url); } catch {}
        if (!next || next.protocol !== "https:") return reject(new Error("unsafe download redirect"));
        return resolve(download(next, redirects - 1));
      }
      if (status !== 200) {
        response.resume();
        return reject(new Error(`GitHub download blocked or unavailable (HTTP ${status})`));
      }
      let size = 0;
      const chunks = [];
      response.on("data", chunk => {
        size += chunk.length;
        if (size > limit) response.destroy(new Error("release archive too large"));
        else chunks.push(chunk);
      });
      response.on("aborted", () => reject(new Error("download interrupted")));
      response.on("end", () => resolve(Buffer.concat(chunks)));
    });
    const timer = setTimeout(() => request.destroy(new Error("download timed out")), 60000);
    request.on("close", () => clearTimeout(timer));
    request.on("error", error => reject(new Error(`cannot reach GitHub (${error.code || error.message})`)));
  });
}

// Check each component below the home directory before descending into it.
// On Windows files inherit the user's profile ACL.
function privateEntry(file, directory) {
  let stat;
  try { stat = fs.lstatSync(file); } catch (error) {
    if (error.code === "ENOENT") return false;
    throw error;
  }
  if (!(directory ? stat.isDirectory() : stat.isFile() && stat.nlink === 1) ||
      (!windows && (stat.uid !== process.getuid() || (stat.mode & 0o7077)))) {
    throw new Error(`unsafe cache entry ${file}`);
  }
  return true;
}

async function cachedBinary(target, filename) {
  const platform = { darwin: "macos", linux: "linux", win32: "windows" }[process.platform];
  const asset = `turbotokens-${platform}-${process.arch}.${windows ? "zip" : "tar.gz"}`;
  if (!archives[asset]) throw new Error(`missing archive checksum for ${target}`);

  const disabled = process.env.TURBOTOKENS_NO_DOWNLOAD === "1";
  const unavailable = new Error("no cached executable and TURBOTOKENS_NO_DOWNLOAD=1");
  let root = os.homedir();
  for (const part of [".turbotokens-npm", version]) {
    root = path.join(root, part);
    if (privateEntry(root, true)) continue;
    if (disabled) throw unavailable;
    try { fs.mkdirSync(root, { mode: 0o700 }); } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
    if (!privateEntry(root, true)) throw new Error("cache directory disappeared");
  }
  const directory = path.join(root, target);
  const binary = path.join(directory, filename);
  function checkedBinary() {
    if (!privateEntry(directory, true) || !privateEntry(binary, false)) {
      throw new Error(`incomplete cache, remove ${directory} and retry`);
    }
    verify(fs.readFileSync(binary), binaries[target], binary);
    return binary;
  }
  if (privateEntry(directory, true)) return checkedBinary();
  if (disabled) throw unavailable;

  console.error(`turbotokens: downloading v${version} for ${target} from GitHub`);
  const bytes = await download(`https://github.com/commits-sh/turbotokens/releases/download/v${version}/${asset}`);
  verify(bytes, archives[asset], asset);
  // Extract only the named member to stdout. Never let tar write files or
  // resolve a program from the project's node_modules/.bin on npx's PATH.
  const tar = windows
    ? path.join(process.env.SystemRoot || "C:\\Windows", "System32", "tar.exe")
    : fs.existsSync("/usr/bin/tar") ? "/usr/bin/tar" : "/bin/tar";
  const stage = fs.mkdtempSync(path.join(root, ".download-"));
  try {
    // Windows tar cannot read a ZIP from a pipe. It gets the verified
    // archive as a file beside, never inside, the directory published below.
    const archive = windows ? path.join(stage, asset) : "-";
    if (windows) fs.writeFileSync(archive, bytes, { flag: "wx" });
    let executable;
    try {
      executable = execFileSync(tar, [windows ? "-xOf" : "-xOzf", archive, filename], {
        input: windows ? undefined : bytes, maxBuffer: limit, stdio: "pipe",
      });
    } catch (error) {
      const reason = String(error.stderr || "").trim().split(/[\r\n]/, 1)[0] || error.code || `exit ${error.status}`;
      throw new Error(`cannot unpack ${asset} with ${tar} (${reason})`);
    }
    verify(executable, binaries[target], filename);
    // Publish a complete nonempty directory atomically. A competing first
    // launch may win. Check the winner before executing it in either case.
    const ready = path.join(stage, target);
    fs.mkdirSync(ready, { mode: 0o700 });
    fs.writeFileSync(path.join(ready, filename), executable, { flag: "wx", mode: 0o700 });
    try { fs.renameSync(ready, directory); } catch (error) {
      if (!privateEntry(directory, true)) throw error;
    }
    return checkedBinary();
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
  }
}

module.exports = { cachedBinary, verify };
