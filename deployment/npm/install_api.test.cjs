// @ts-check
"use strict";

const assert = require("node:assert/strict");
const { execFile, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const { promisify } = require("node:util");
const { gzipSync } = require("node:zlib");

const execFileAsync = promisify(execFile);
const exeName = os.platform() === "win32" ? "dprint.exe" : "dprint";
const exeContent = Buffer.from("test executable");
const version = "0.0.0";

/**
 * @param name {string}
 * @param content {Buffer}
 */
function createTarball(name, content) {
  const header = Buffer.alloc(512);

  header.write("package/" + name);
  header.write("0000755\0", 100);
  header.write(content.length.toString(8).padStart(11, "0") + "\0", 124);
  header.fill(32, 148, 156);
  header.write("0", 156);
  header.write("ustar\0", 257);
  header.write("00", 263);

  const checksum = header.reduce((sum, byte) => sum + byte, 0);
  header.write(checksum.toString(8).padStart(6, "0") + "\0 ", 148);

  const padding = (512 - content.length % 512) % 512;

  return gzipSync(Buffer.concat([
    header,
    content,
    Buffer.alloc(padding + 1024),
  ]));
}

const installScript = `
  const cp = require("node:child_process");
  const execFile = cp.execFile;
  let curlRequested = false;

  // Simulate an environment without curl.
  cp.execFile = (file, args, options, callback) => {
    if (file === "curl") {
      curlRequested = true;
      process.nextTick(() => callback(Object.assign(new Error("curl not available"), { code: "ENOENT" })));
      return;
    }
    return execFile(file, args, options, callback);
  };

  require("./install_api.cjs").runInstall().then(() => {
    // ensure the stub was hit so this doesn't silently test curl instead
    if (!curlRequested) {
      throw new Error("The installer never tried curl.");
    }
  }).catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
`;

for (const redirect of [false, true]) {
  test(`downloads over HTTP without curl${redirect ? " with redirect" : ""}`, async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "dprint-install-test-"));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));

    fs.copyFileSync(
      path.join(__dirname, "install_api.cjs"),
      path.join(dir, "install_api.cjs"),
    );

    fs.writeFileSync(
      path.join(dir, "package.json"),
      JSON.stringify({ version }),
    );

    const hash = createHash("sha256").update(exeContent).digest("hex");
    const target = `${os.platform()}-${os.arch()}`;
    const targets = os.platform() === "linux"
      ? [`${target}-glibc`, `${target}-musl`]
      : [target];

    fs.writeFileSync(
      path.join(dir, "hashes.json"),
      JSON.stringify(Object.fromEntries(targets.map(target => [target, hash]))),
    );

    const expectedPaths = targets.map(
      target => `/@dprint/${target}/-/${target}-${version}.tgz`,
    );

    const tarball = createTarball(exeName, exeContent);
    /** @type {string[]} */
    const requests = [];

    const server = http.createServer((req, res) => {
      const url = req.url ?? "";
      requests.push(url);
      res.setHeader("Connection", "close");

      if (expectedPaths.includes(url)) {
        if (redirect) {
          res.writeHead(302, { Location: "/download" }).end();
        } else {
          res.end(tarball);
        }
      } else if (redirect && url === "/download") {
        res.end(tarball);
      } else {
        res.writeHead(404).end();
      }
    });

    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => resolve(undefined));
    });

    t.after(() => new Promise(resolve => server.close(resolve)));
    const address = /** @type {import("node:net").AddressInfo} */ (server.address());

    try {
      await execFileAsync(process.execPath, ["-e", installScript], {
        cwd: dir,
        env: {
          ...process.env,
          npm_config_registry: `http://127.0.0.1:${address.port}`,
        },
        timeout: 10000,
      });
    } catch (err) {
      const error = /** @type {{ signal?: string; code?: string | number; stderr?: string }} */ (err);
      const status = error.signal || error.code;
      const stderr = error.stderr?.trim();
      throw new Error(`Installer process failed (${status})${stderr ? `\n${stderr}` : ""}`);
    }

    assert.deepEqual(fs.readFileSync(path.join(dir, exeName)), exeContent);

    assert.ok(
      expectedPaths.includes(requests[0]),
      `Unexpected tarball path: ${requests[0]}`,
    );

    if (redirect) {
      assert.deepEqual(requests, [requests[0], "/download"]);
    } else {
      assert.deepEqual(requests, [requests[0]]);
    }
  });
}

/** @param t {import("node:test").TestContext} */
function setupWindowsShims(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "dprint-shim-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));

  const packageDir = path.join(dir, "node_modules", "dprint");
  const binDir = path.join(dir, "node_modules", ".bin");
  fs.mkdirSync(packageDir, { recursive: true });
  fs.mkdirSync(binDir, { recursive: true });
  fs.copyFileSync(path.join(__dirname, "install_api.cjs"), path.join(packageDir, "install_api.cjs"));
  // the shim npm creates, which replaceBinEntry looks for
  fs.writeFileSync(path.join(binDir, "dprint.cmd"), "@\"%~dp0\\..\\dprint\\bin.cjs\" %*\r\n");
  // use node as a stand-in for the dprint executable
  const exePath = path.join(packageDir, "dprint.exe");
  try {
    fs.linkSync(process.execPath, exePath);
  } catch {
    fs.copyFileSync(process.execPath, exePath);
  }

  require(path.join(packageDir, "install_api.cjs")).replaceBinEntry(exePath);
  assert.ok(!fs.readFileSync(path.join(binDir, "dprint.cmd"), "utf8").includes("bin.cjs"));

  // run from a different directory than the shim's so a %~dp0 that resolves
  // to the cwd won't find the executable
  const cwd = path.join(dir, "cwd");
  fs.mkdirSync(cwd);
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => key.toUpperCase() !== "PATH"));
  env.PATH = binDir + path.delimiter + (process.env.PATH ?? "");
  return { cwd, env };
}

test("rewritten .cmd shim works when invoked with a quoted name via the PATH", {
  skip: os.platform() !== "win32" && "only applies to windows",
}, async (t) => {
  const { cwd, env } = setupWindowsShims(t);
  fs.writeFileSync(path.join(cwd, "exit.js"), "process.exit(7);");

  /** @param command {string} */
  const runCmd = (command) =>
    execFileAsync("cmd.exe", ["/d", "/s", "/c", `"${command}"`], {
      cwd,
      env,
      windowsVerbatimArguments: true,
    }).then(
      ({ stdout }) => ({ code: 0, stdout }),
      (/** @type {any} */ err) => ({ code: err.code, stdout: err.stdout + err.stderr }),
    );

  assert.deepEqual(await runCmd(`"dprint" -v`), { code: 0, stdout: process.version + "\r\n" });
  assert.equal((await runCmd(`"dprint" exit.js`)).code, 7);
});

test("rewritten .ps1 shim forwards UTF-8 pipeline input and otherwise inherits stdin", {
  skip: os.platform() !== "win32" && "only applies to windows",
}, (t) => {
  const { cwd, env } = setupWindowsShims(t);
  // Report the actual bytes without a second conversion through the console's encoding.
  fs.writeFileSync(path.join(cwd, "echo.js"), "console.log(require('fs').readFileSync(0).toString('hex')); process.exitCode = 7;");

  const inherited = "inherited हिन्दी.ts";
  for (const [command, expected] of [
    ["'café.ts', 'हिन्दी नाम.ts', 'ਪੰਜਾਬ.ts' | dprint.ps1 echo.js", "café.ts\r\nहिन्दी नाम.ts\r\nਪੰਜਾਬ.ts\r\n"],
    ["@() | dprint.ps1 echo.js", ""],
    ["dprint.ps1 echo.js", inherited],
  ]) {
    const script = "$previous = $OutputEncoding; " + command
      + "; if (![object]::ReferenceEquals($previous, $OutputEncoding)) { exit 8 }; exit $LASTEXITCODE";
    const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], {
      cwd,
      env,
      input: inherited,
      encoding: "utf8",
      timeout: 10000,
      windowsHide: true,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 7, result.stderr);
    assert.equal(result.stdout.trim(), Buffer.from(expected).toString("hex"));
  }
});
