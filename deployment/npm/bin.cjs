#!/usr/bin/env node

// @ts-check
const path = require("path");
const child_process = require("child_process");
const os = require("os");
const fs = require("fs");

const exePath = path.join(__dirname, os.platform() === "win32" ? "dprint.exe" : "dprint");

if (!fs.existsSync(exePath)) {
  require("./install_api.cjs").runInstall()
    .then(runDprintExe)
    .catch(err => {
      if (err !== undefined && typeof err.message === "string") {
        console.error(err.message);
      } else {
        console.error(err);
      }
      process.exit(1);
    });
} else {
  // only done when nothing has been written to stdio yet because node may have
  // made those file descriptors non-blocking, which dprint would then inherit
  tryReplaceProcess(exePath);
  runDprintExe(exePath);
}

/** @param exePath {string} */
function runDprintExe(exePath) {
  const result = child_process.spawnSync(
    exePath,
    process.argv.slice(2),
    { stdio: "inherit" },
  );
  if (result.error) {
    if (!fs.existsSync(exePath)) {
      throw new Error(
        "Could not find exe at path '" + exePath
          + "'. Maybe try installing dprint again.",
      );
    }
    throw result.error;
  }

  process.exit(result.status ?? 1);
}

/**
 * Replaces this node process with dprint when supported (Node 22.15+/23.11+,
 * not on Windows). This way signals sent to this process, such as a SIGTERM from
 * a process manager or a timeout, go straight to dprint instead of only killing
 * node and leaving dprint running, and node doesn't stay in memory for the run.
 * Returns when the process can't be replaced so the caller can spawn instead.
 * @param exePath {string}
 */
function tryReplaceProcess(exePath) {
  // typed loosely because process.execve isn't in older @types/node
  /** @type {any} */
  const nodeProcess = process;
  if (typeof nodeProcess.execve !== "function" || os.platform() === "win32") {
    return;
  }
  // a failing execve syscall exits the process rather than throwing, so
  // ensure the binary is there first in order to keep the spawn fallback's error
  if (!fs.existsSync(exePath)) {
    return;
  }
  // process.execve is experimental and warns about it on every run
  const emitWarning = nodeProcess.emitWarning;
  nodeProcess.emitWarning = (/** @type {any[]} */ ...args) => {
    if (args[1] === "ExperimentalWarning" && String(args[0]).includes("process.execve")) {
      return;
    }
    return emitWarning.apply(process, args);
  };
  try {
    nodeProcess.execve(exePath, [exePath, ...process.argv.slice(2)]);
  } catch {
    // ex. unsupported platform, so fall back to spawning
  } finally {
    nodeProcess.emitWarning = emitWarning;
  }
}
