import { strict as assert } from "node:assert";
import { test } from "node:test";

import { findOnPath } from "./binary.js";

test("findOnPath searches a POSIX PATH", () => {
  const result = findOnPath(
    "spellotron",
    { PATH: "/missing:/tools" },
    "linux",
    (candidate) => {
      if (candidate !== "/tools/spellotron") {
        throw new Error("not executable");
      }
    },
  );

  assert.equal(result, "/tools/spellotron");
});

test("findOnPath applies PATHEXT on Windows", () => {
  const attempted: string[] = [];
  const result = findOnPath(
    "spellotron",
    { PATH: String.raw`C:\missing;D:\tools`, PATHEXT: ".COM;.EXE" },
    "win32",
    (candidate) => {
      attempted.push(candidate);
      if (candidate !== String.raw`D:\tools\spellotron.EXE`) {
        throw new Error("not executable");
      }
    },
  );

  assert.equal(result, String.raw`D:\tools\spellotron.EXE`);
  assert.deepEqual(attempted, [
    String.raw`C:\missing\spellotron.COM`,
    String.raw`C:\missing\spellotron.EXE`,
    String.raw`D:\tools\spellotron.COM`,
    String.raw`D:\tools\spellotron.EXE`,
  ]);
});

test("findOnPath returns undefined without PATH", () => {
  assert.equal(findOnPath("spellotron", {}, "linux"), undefined);
});
