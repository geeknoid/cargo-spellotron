"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { spawnSync } = require("node:child_process");

const release = require("../lib/release");
const launcher = require("../lib/launcher");

function scratch() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "spellotron-npm-test-"));
}

function makeTar(dir, name, contents) {
  const staging = fs.mkdtempSync(path.join(dir, "stage-"));
  for (const [file, data] of Object.entries(contents)) {
    fs.writeFileSync(path.join(staging, file), data);
  }
  const archive = path.join(dir, name);
  const result = spawnSync("tar", ["-czf", archive, "-C", staging, ...Object.keys(contents)]);
  assert.equal(result.status, 0, "tar fixture creation failed");
  return archive;
}

test("every host maps to a published target", () => {
  for (const [key, target] of Object.entries(release.HOST_TARGETS)) {
    const [platform, arch] = key.split("/");
    const resolved = release.resolveTarget(platform, arch);
    assert.equal(resolved.target, target);
    assert.equal(resolved.extension, release.RELEASE_TARGETS[target]);
  }
});

test("all eight release targets are known with the right extension", () => {
  assert.equal(Object.keys(release.RELEASE_TARGETS).length, 8);
  for (const [target, extension] of Object.entries(release.RELEASE_TARGETS)) {
    const expected = target.endsWith("windows-msvc") ? "zip" : "tar.gz";
    assert.equal(extension, expected);
  }
});

test("an unsupported platform is reported by name", () => {
  assert.throws(() => release.resolveTarget("sunos", "sparc"), release.ReleaseError);
});

test("executable name and urls follow the published scheme", () => {
  assert.equal(release.executableName("x86_64-pc-windows-msvc"), "spellotron.exe");
  assert.equal(release.executableName("aarch64-apple-darwin"), "spellotron");
  const { archive, checksum } = release.releaseUrls("1.2.3", "aarch64-apple-darwin", "tar.gz");
  assert.ok(archive.endsWith("/v1.2.3/spellotron-aarch64-apple-darwin.tar.gz"));
  assert.equal(checksum, `${archive}.sha256`);
});

test("checksum parsing rejects malformed sidecars", () => {
  const digest = "a".repeat(64);
  assert.equal(release.parseChecksum(`${digest}  spellotron.tar.gz\n`), digest);
  for (const bad of ["", "z".repeat(64), "short  file"]) {
    assert.throws(() => release.parseChecksum(bad), release.ReleaseError);
  }
});

test("checksum verification accepts a match and rejects tampering", () => {
  const data = Buffer.from("a release archive");
  const crypto = require("node:crypto");
  const digest = crypto.createHash("sha256").update(data).digest("hex");
  release.verifyChecksum(data, `${digest}  spellotron.tar.gz\n`);
  assert.throws(
    () => release.verifyChecksum(Buffer.from("tampered"), `${digest}  x\n`),
    release.ReleaseError,
  );
});

test("cache path honors the override", () => {
  const env = { SPELLOTRON_CACHE_DIR: path.join(path.sep, "custom", "cache") };
  const binary = release.cachedBinary("1.0.0", "x86_64-apple-darwin", env, "darwin");
  assert.equal(
    binary,
    path.join(path.sep, "custom", "cache", "1.0.0", "x86_64-apple-darwin", "spellotron"),
  );
});

test("extraction pulls only the binary and marks it executable", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "spellotron-x86_64-unknown-linux-musl.tar.gz", {
      spellotron: "binary",
      "README.md": "docs",
      LICENSE: "mit",
    });
    const out = release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest"));
    assert.equal(fs.readFileSync(out, "utf8"), "binary");
    fs.accessSync(out, fs.constants.X_OK);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("safeMember rejects traversal, absolute, and backslash paths", () => {
  assert.equal(release.safeMember("spellotron"), true);
  assert.equal(release.safeMember("dir/spellotron"), true);
  assert.equal(release.safeMember("../escape"), false);
  assert.equal(release.safeMember("/etc/passwd"), false);
  assert.equal(release.safeMember("C:\\evil"), false);
  assert.equal(release.safeMember("a\\b"), false);
  assert.equal(release.safeMember(""), false);
});

test("extraction rejects an archive member that escapes the destination", () => {
  const dir = scratch();
  try {
    const staging = fs.mkdtempSync(path.join(dir, "stage-"));
    fs.writeFileSync(path.join(staging, "escape"), "x");
    const archive = path.join(dir, "evil.tar.gz");
    const built = spawnSync("tar", [
      "-czf",
      archive,
      "-C",
      staging,
      "--transform",
      "s,^escape,../escape,",
      "escape",
    ]);
    if (built.status !== 0) {
      // GNU tar's --transform is unavailable here (e.g. bsdtar); skip rather than fail.
      return;
    }
    assert.throws(
      () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
      release.ReleaseError,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("extraction rejects symbolic and hard links", () => {
  for (const linkType of ["symbolic", "hard"]) {
    const dir = scratch();
    try {
      const staging = fs.mkdtempSync(path.join(dir, "stage-"));
      fs.writeFileSync(path.join(staging, "target"), "outside");
      if (linkType === "symbolic") {
        fs.symlinkSync("target", path.join(staging, "spellotron"));
      } else {
        fs.linkSync(path.join(staging, "target"), path.join(staging, "spellotron"));
      }
      const archive = path.join(dir, `${linkType}.tar.gz`);
      const built = spawnSync("tar", ["-czf", archive, "-C", staging, "target", "spellotron"]);
      assert.equal(built.status, 0, "tar link fixture creation failed");

      assert.throws(
        () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
        release.ReleaseError,
      );
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("a missing binary in the archive is reported", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "empty.tar.gz", { "README.md": "docs" });
    assert.throws(
      () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
      release.ReleaseError,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("install is atomic, executable, and leaves no staging behind", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "src.tar.gz", { spellotron: "payload" });
    const buffer = fs.readFileSync(archive);
    const env = { SPELLOTRON_CACHE_DIR: path.join(dir, "cache") };
    const installed = release.installAtomically(
      buffer,
      "2.0.0",
      "x86_64-unknown-linux-musl",
      "tar.gz",
      env,
      "linux",
    );
    assert.equal(fs.readFileSync(installed, "utf8"), "payload");
    fs.accessSync(installed, fs.constants.X_OK);
    const leftovers = fs
      .readdirSync(path.dirname(installed))
      .filter((entry) => entry.startsWith(".spellotron-"));
    assert.deepEqual(leftovers, []);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function fakeStream(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
  let done = false;
  return {
    getReader() {
      return {
        async read() {
          if (done) return { done: true, value: undefined };
          done = true;
          return { done: false, value: buf };
        },
        releaseLock() {},
        cancel() {},
      };
    },
  };
}

test("download refuses an oversized declared length", async () => {
  const fakeFetch = async () => ({
    ok: true,
    headers: { get: (key) => (key === "content-length" ? String(release.MAX_ARCHIVE_BYTES + 1) : null) },
    body: fakeStream(""),
  });
  await assert.rejects(() => release.download("https://example/archive", fakeFetch), release.ReleaseError);
});

test("download retries a transient failure then succeeds", async () => {
  const payload = Buffer.from("the archive bytes");
  let calls = 0;
  const fakeFetch = async () => {
    calls += 1;
    if (calls < 2) {
      throw new Error("transient network error");
    }
    return {
      ok: true,
      headers: { get: () => String(payload.length) },
      body: fakeStream(payload),
    };
  };
  const data = await release.download("https://example/archive", fakeFetch);
  assert.equal(Buffer.from(data).toString("utf8"), "the archive bytes");
  assert.equal(calls, 2);
});

test("download aborts a streaming body that exceeds the limit without Content-Length", async () => {
  let producerCancelled = false;
  const oversizeChunk = Buffer.alloc(release.MAX_ARCHIVE_BYTES + 1);
  const fakeFetch = async () => ({
    ok: true,
    headers: { get: () => null },
    body: {
      getReader() {
        let sent = false;
        return {
          async read() {
            if (sent) return { done: true, value: undefined };
            sent = true;
            return { done: false, value: oversizeChunk };
          },
          releaseLock() {},
          cancel() {
            producerCancelled = true;
          },
        };
      },
    },
  });
  await assert.rejects(() => release.download("https://example/archive", fakeFetch), release.ReleaseError);
  assert.ok(producerCancelled, "the producer must be cancelled without delivering the full response");
});

test("ensureBinary downloads once and then serves the cache", async () => {
  const dir = scratch();
  const originalDownload = release.download;
  const env = { SPELLOTRON_CACHE_DIR: path.join(dir, "cache") };
  process.env.SPELLOTRON_CACHE_DIR = env.SPELLOTRON_CACHE_DIR;
  try {
    const { target, extension } = release.resolveTarget();
    const archive = makeTar(dir, "release-archive", {
      [release.executableName(target)]: "#!/bin/true\n",
    });
    const buffer = fs.readFileSync(archive);
    const crypto = require("node:crypto");
    const digest = crypto.createHash("sha256").update(buffer).digest("hex");

    let fetches = 0;
    release.download = async (url) => {
      fetches += 1;
      if (url.endsWith(".sha256")) {
        return Buffer.from(`${digest}  archive\n`);
      }
      return buffer;
    };
    void extension;

    const first = await launcher.ensureBinary("3.1.4", env);
    assert.ok(fs.existsSync(first));
    assert.equal(fetches, 2); // checksum + archive
    const second = await launcher.ensureBinary("3.1.4", env);
    assert.equal(first, second);
    assert.equal(fetches, 2); // served from cache, no new fetches
  } finally {
    release.download = originalDownload;
    delete process.env.SPELLOTRON_CACHE_DIR;
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("SIGINT produces exit code 130", () => {
  assert.equal(launcher.signalExitCode("SIGINT"), 130);
});

test("SIGTERM produces exit code 143", () => {
  assert.equal(launcher.signalExitCode("SIGTERM"), 143);
});

test("SIGKILL produces exit code 137", () => {
  assert.equal(launcher.signalExitCode("SIGKILL"), 137);
});

test("an unknown signal falls back to 128", () => {
  assert.equal(launcher.signalExitCode("SIGUNKNOWN"), 128);
});
