// @ts-check
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

const supportsExecve = typeof (/** @type {any} */ (process)).execve === "function";

test("runs the dprint executable", { skip: os.platform() === "win32" && "uses a shell script as the executable" }, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "dprint-bin-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));

  fs.copyFileSync(path.join(__dirname, "bin.cjs"), path.join(dir, "bin.cjs"));
  // stands in for dprint by printing its pid and args, then exiting with a
  // code that's distinguishable from a crash
  fs.writeFileSync(path.join(dir, "dprint"), "#!/bin/sh\necho \"$$ $*\"\nexit 3\n", { mode: 0o755 });

  const result = await run(process.execPath, [path.join(dir, "bin.cjs"), "fmt", "--staged"]);

  assert.equal(result.stderr, "");
  assert.equal(result.code, 3);
  const [pid, ...args] = result.stdout.trim().split(" ");
  assert.deepEqual(args, ["fmt", "--staged"]);
  if (supportsExecve) {
    // dprint should have replaced the node process
    assert.equal(Number(pid), result.pid);
  } else {
    assert.notEqual(Number(pid), result.pid);
  }
});

/**
 * @param file {string}
 * @param args {string[]}
 * @returns {Promise<{ pid: number | undefined; code: number | null; stdout: string; stderr: string }>}
 */
function run(file, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(file, args, { timeout: 10000 });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", data => stdout += data);
    child.stderr.on("data", data => stderr += data);
    child.on("error", reject);
    child.on("close", code => resolve({ pid: child.pid, code, stdout, stderr }));
  });
}
