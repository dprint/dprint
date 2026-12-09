---
title: Gleam Plugin
description: Documentation on the Gleam code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Gleam code via `gleam format`. It runs the formatter from the Gleam compiler compiled to Wasm, so it formats exactly like `gleam format`.

Formats .gleam files.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add gleam
```

This will update your config file to have an entry for the plugin.

```json
{
  "plugins": [
    "npm:@dprint/gleam@x.x.x"
  ]
}
```

## Configuration

There's nothing to configure, since `gleam format` has no formatting options. The global configuration doesn't apply either, so files are always indented with two spaces, wrapped at 80 columns, and have LF newlines, like with `gleam format`.
