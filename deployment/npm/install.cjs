// @ts-check
"use strict";

const api = require("./install_api.cjs");
api.runInstall().then(exePath => {
  try {
    api.replaceBinEntry(exePath);
  } catch (_err) {
    // ignore - falls back to bin.cjs
  }
}).catch(err => {
  // handled explicitly because older node versions only warn about
  // unhandled rejections, which would make the install appear to succeed
  console.error(err);
  process.exit(1);
});
