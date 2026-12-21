---
title: apfmt Plugin
description: Documentation on the apfmt (Rust) code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Rust code via [apfmt](https://github.com/spirali/apfmt). It runs apfmt's own code compiled to Wasm, so it formats like the apfmt CLI without needing Rust installed.

Formats .rs files.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add apfmt
```

This will update your config file to have an entry for the plugin. Then optionally specify an `"apfmt"` property to add configuration:

```jsonc
{
  "apfmt": {
    // apfmt's config goes here
    "edition": "2024"
  },
  "plugins": [
    "npm:@dprint/apfmt@x.x.x"
  ]
}
```

The plugin doesn't read `apfmt.toml`, `rustfmt.toml`, or `Cargo.toml`, so put options in the `"apfmt"` property instead and set `edition` to your crate's edition (it defaults to `"2024"`).
