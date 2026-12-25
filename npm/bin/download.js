"use strict";

const { createHash } = require("crypto");
const fs = require("fs");
const https = require("https");
const os = require("os");
const path = require("path");
const zlib = require("zlib");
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

// Read one regular file from a verified release archive in memory. No tar,
// gzip or unzip program: those can be replaced through PATH, and Windows tar
// cannot read a ZIP from a pipe.
function member(archive, filename) {
  if (windows) {
    let end = archive.length - 22;
    while (end >= 0 && archive.readUInt32LE(end) !== 0x06054b50) end--;
    let at = end < 0 ? 0 : archive.readUInt32LE(end + 16);
    for (let left = end < 0 ? 0 : archive.readUInt16LE(end + 10); left > 0; left--) {
      if (archive.readUInt32LE(at) !== 0x02014b50) break;
      const nameEnd = at + 46 + archive.readUInt16LE(at + 28);
      if (archive.toString("utf8", at + 46, nameEnd) === filename) {
        const local = archive.readUInt32LE(at + 42);
        const start = local + 30 + archive.readUInt16LE(local + 26) + archive.readUInt16LE(local + 28);
        const data = archive.slice(start, start + archive.readUInt32LE(at + 20));
        return archive.readUInt16LE(at + 10) === 0 ? data : zlib.inflateRawSync(data, { maxOutputLength: limit });
      }
      at = nameEnd + archive.readUInt16LE(at + 30) + archive.readUInt16LE(at + 32);
    }
  } else {
    const tar = zlib.gunzipSync(archive, { maxOutputLength: limit });
    const text = (start, end) => tar.toString("utf8", start, end).split("\0", 1)[0];
    for (let at = 0; at + 512 <= tar.length && tar[at] !== 0;) {
      const size = parseInt(text(at + 124, at + 136), 8) || 0;
      // Type "0" or NUL is a regular file. Links and metadata never match.
      if ((tar[at + 156] === 48 || tar[at + 156] === 0) && text(at, at + 100).replace(/^\.\//, "") === filename) {
        return tar.slice(at + 512, at + 512 + size);
      }
      at += 512 + Math.ceil(size / 512) * 512;
    }
  }
  throw new Error("not found");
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
        const error = new Error(`GitHub download blocked or unavailable (HTTP ${status})`);
        error.retry = status === 408 || status === 429 || status >= 500;
        return reject(error);
      }
      let size = 0;
      const chunks = [];
      response.on("data", chunk => {
        size += chunk.length;
        if (size <= limit) return chunks.push(chunk);
        // Settle first. Closing the response also reports an interruption.
        reject(new Error("release archive too large"));
        response.destroy();
      });
      response.on("aborted", () => reject(Object.assign(new Error("download interrupted"), { retry: true })));
      response.on("end", () => resolve(Buffer.concat(chunks)));
    });
    const timer = setTimeout(() => request.destroy(new Error("download timed out")), 60000);
    request.on("close", () => clearTimeout(timer));
    request.on("error", error => reject(Object.assign(new Error(`cannot reach GitHub (${error.code || error.message})`), {
      retry: ["ECONNRESET", "ETIMEDOUT", "EAI_AGAIN"].includes(error.code),
    })));
  });
}

// Start each retry from the release URL, never from an expired redirect.
async function fetchArchive(url) {
  for (let attempt = 1; ; attempt++) {
    try { return await download(url); } catch (error) {
      if (attempt === 3 || !error.retry) {
        // Node only follows proxy settings when asked, from 22.21 and 24 on.
        // npm keeps its own proxy settings to itself.
        const env = process.env;
        if (env.HTTPS_PROXY || env.https_proxy) error.message += ". Behind a proxy, set NODE_USE_ENV_PROXY=1 with Node 22.21, 24 or later";
        else if (env.npm_config_https_proxy || env.npm_config_proxy) error.message += ". Behind a proxy, set HTTPS_PROXY and NODE_USE_ENV_PROXY=1 with Node 22.21, 24 or later";
        throw error;
      }
      await new Promise(resolve => setTimeout(resolve, 500 * attempt));
    }
  }
}

// Check each component below the home directory before descending into it.
// Nobody else may own or change it. Reading is harmless, so folders restored
// from a backup (0755) or inside a shared-group home (setgid) are fine. The
// program itself is checked again on every run.
// On Windows files inherit the user's profile ACL.
function privateEntry(file, directory) {
  let stat;
  try { stat = fs.lstatSync(file); } catch (error) {
    if (error.code === "ENOENT") return false;
    throw error;
  }
  if (!(directory ? stat.isDirectory() : stat.isFile() && stat.nlink === 1) ||
      (!windows && (stat.uid !== process.getuid() || (stat.mode & 0o022)))) {
    throw new Error(`unsafe cache entry ${file}, remove it and retry`);
  }
  return true;
}

async function cachedBinary(target, filename) {
  const platform = { darwin: "macos", linux: "linux", win32: "windows" }[process.platform];
  const asset = `turbotokens-${platform}-${process.arch}.${windows ? "zip" : "tar.gz"}`;
  if (!archives[asset]) throw new Error(`missing archive checksum for ${target}`);

  const disabled = process.env.TURBOTOKENS_NO_DOWNLOAD === "1";
  const unavailable = new Error("no cached executable and TURBOTOKENS_NO_DOWNLOAD=1");
  const home = os.homedir();
  // An empty HOME would put the cache in the current project.
  if (!path.isAbsolute(home)) throw new Error("cannot find your home directory");
  const parents = [path.join(home, ".turbotokens-npm")];
  parents.push(path.join(parents[0], version));
  for (const parent of parents) {
    if (privateEntry(parent, true)) continue;
    if (disabled) throw unavailable;
    try { fs.mkdirSync(parent, { mode: 0o700 }); } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
    if (!privateEntry(parent, true)) throw new Error("cache directory disappeared");
  }
  const root = parents[1];
  const directory = path.join(root, target);
  const binary = path.join(directory, filename);
  function checkedBinary() {
    if (!parents.every(parent => privateEntry(parent, true))
        || !privateEntry(directory, true) || !privateEntry(binary, false)) {
      throw new Error(`incomplete cache, remove ${directory} and retry`);
    }
    verify(fs.readFileSync(binary), binaries[target], binary);
    return binary;
  }
  if (privateEntry(directory, true)) return checkedBinary();
  if (disabled) throw unavailable;

  console.error(`turbotokens: downloading v${version} for ${target} from GitHub`);
  const bytes = await fetchArchive(`https://github.com/commits-sh/turbotokens/releases/download/v${version}/${asset}`);
  verify(bytes, archives[asset], asset);
  let executable;
  try { executable = member(bytes, filename); } catch (error) {
    throw new Error(`cannot unpack ${asset} (${error.code || error.message})`);
  }
  verify(executable, binaries[target], filename);
  // The folders were checked before the download. Check them again now.
  if (!parents.every(parent => privateEntry(parent, true))) throw new Error("cache directory disappeared");
  // Publish a complete nonempty directory atomically. A competing first
  // launch may win. Check the winner before executing it in either case.
  const stage = fs.mkdtempSync(path.join(root, ".download-"));
  try {
    fs.writeFileSync(path.join(stage, filename), executable, { flag: "wx", mode: 0o700 });
    try { fs.renameSync(stage, directory); } catch (error) {
      if (!privateEntry(directory, true)) throw error;
    }
    return checkedBinary();
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
  }
}

module.exports = { cachedBinary, member, verify };
