---
title: Jolt Plugin (Java)
description: Documentation on the Jolt Java code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Plugin that formats Java files (`.java`) via [Jolt](https://github.com/sargunv/jolt).

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add jolt
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"jolt"` property to add configuration:

```jsonc
{
  "jolt": {
    // jolt config goes here
  },
  "plugins": [
    "https://plugins.dprint.dev/sargunv/jolt-x.x.x.wasm"
  ]
}
```

## Configuration

Read the [full documentation site](https://code.sargunv.dev/jolt/) for details on Jolt's formatting style and configuration.
