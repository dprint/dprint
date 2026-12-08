---
title: rustfmt Plugin
description: Documentation on the rustfmt (Rust) code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Rust code via [rustfmt](https://github.com/rust-lang/rustfmt). It runs the rustfmt from the latest stable Rust release compiled to Wasm, so it formats like `cargo fmt` without needing Rust installed.

Formats .rs files.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add rustfmt
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"rustfmt"` property to add configuration:

```jsonc
{
  "rustfmt": {
    // rustfmt's config goes here, with the same names as in a rustfmt.toml
    "edition": "2021"
  },
  "plugins": [
    "npm:@dprint/rustfmt@x.x.x"
  ]
}
```

The plugin doesn't read `rustfmt.toml` files or `Cargo.toml`, so set `edition` to your crate's edition. It defaults to `"2024"`.
