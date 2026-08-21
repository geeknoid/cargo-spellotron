"use strict";

const fs = require("node:fs");
const { spawnSync } = require("node:child_process");

const release = require("./release");

// The version of the release to fetch is this package's own version, so the npm
// package and the GitHub release always move together.
function packageVersion() {
  // eslint-disable-next-line global-require
  return require("../package.json").version;
}

async function ensureBinary(version, env = process.env) {
  const { target, extension } = release.resolveTarget();
  const cached = release.cachedBinary(version, target, env);
  try {
    fs.accessSync(cached, fs.constants.X_OK);
    return cached;
  } catch {
    // Not cached yet; fall through to download it once.
  }

  const { archive, checksum } = release.releaseUrls(version, target, extension);
  const sidecar = (await release.download(checksum)).toString("utf8");
  const archiveBuffer = await release.download(archive);
  release.verifyChecksum(archiveBuffer, sidecar);

  return release.installAtomically(archiveBuffer, version, target, extension, env);
}

async function main(argv = process.argv.slice(2)) {
  let binary;
  try {
    binary = await ensureBinary(packageVersion());
  } catch (error) {
    process.stderr.write(`spellotron: ${error.message}\n`);
    return 1;
  }

  const result = spawnSync(binary, argv, { stdio: "inherit" });
  if (result.error) {
    process.stderr.write(`spellotron: ${result.error.message}\n`);
    return 1;
  }
  if (typeof result.status === "number") {
    return result.status;
  }
  // Terminated by a signal: mirror the shell convention of 128 + signal number.
  if (result.signal) {
    return signalExitCode(result.signal);
  }
  return 1;
}

function signalExitCode(signal) {
  const signals = require("node:os").constants.signals;
  const num = signals[signal];
  return num !== undefined ? 128 + num : 128;
}

module.exports = { ensureBinary, main, packageVersion, signalExitCode };
