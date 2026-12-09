---
title: rubyfmt Plugin
description: Documentation on the rubyfmt code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Ruby code via [rubyfmt](https://github.com/fables-tales/rubyfmt). It runs rubyfmt and the Prism parser compiled to Wasm, so Ruby doesn't need to be installed.

Formats .rb, .rbi, .rake, .gemspec and .ru files, along with Gemfile and Rakefile.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add rubyfmt
```

This will update your config file to have an entry for the plugin.

```json
{
  "plugins": [
    "npm:@dprint/rubyfmt@x.x.x"
  ]
}
```

## Configuration

rubyfmt has no formatting options, so files are always indented with two spaces and wrapped at 120 columns, and the global `lineWidth`, `indentWidth` and `useTabs` don't apply. The only option is `newLineKind`, which defaults to the global `newLineKind`, or `"lf"`.

```json
{
  "rubyfmt": {
    "newLineKind": "crlf"
  }
}
```

The rubyfmt CLI's `--header-opt-in` and `--header-opt-out` aren't supported, so use dprint's `excludes` to skip files.
