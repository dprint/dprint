---
title: Fantomas Plugin (F#)
description: Documentation on the Fantomas code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats F# code via [Fantomas](https://github.com/fsprojects/fantomas).

Formats .fs, .fsx, and .fsi files, with .fsi files parsed as signature files like the Fantomas CLI does. Unlike the Fantomas CLI, it doesn't format .ml and .mli files by default, since those are usually OCaml. Add them with `"associations"`, as in the example below.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add fantomas
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"fantomas"` property to add configuration:

```json
{
  "fantomas": {
    // fantomas's config goes here
    // ex. also format .ml and .mli files
    "associations": ["**/*.{ml,mli}"]
  },
  "plugins": [
    "npm:@dprint/fantomas@x.x.x"
  ]
}
```
