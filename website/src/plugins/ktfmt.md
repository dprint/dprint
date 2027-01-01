---
title: ktfmt Plugin (Kotlin)
description: Documentation on the ktfmt code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Kotlin code (`.kt` and `.kts`) via [ktfmt](https://github.com/Kotlin/ktfmt).

Runs as a standalone native executable on Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`), without needing Java or `ktfmt` installed.

<div class="message is-warning">
  <div class="message-body">
    This is a process plugin. Using this will cause the CLI to download, run, and communicate with a separate process that is not sandboxed (unlike Wasm plugins).
  </div>
</div>

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add ktfmt
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"ktfmt"` property to add configuration:

```jsonc
{
  "ktfmt": {
    // ktfmt's config goes here
  },
  "plugins": [
    "npm:@dprint/ktfmt@x.x.x/plugin.json@<checksum>"
  ]
}
```
