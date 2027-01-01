---
title: google-java-format Plugin (Java)
description: Documentation on the google-java-format code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats Java code (`.java`) via [google-java-format](https://github.com/google/google-java-format).

Runs as a standalone native executable on Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`), without needing Java or `google-java-format` installed.

<div class="message is-warning">
  <div class="message-body">
    This is a process plugin. Using this will cause the CLI to download, run, and communicate with a separate process that is not sandboxed (unlike Wasm plugins).
  </div>
</div>

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add google-java-format
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"googleJavaFormat"` property to add configuration:

```jsonc
{
  "googleJavaFormat": {
    // google-java-format's config goes here
  },
  "plugins": [
    "npm:@dprint/google-java-format@x.x.x/plugin.json@<checksum>"
  ]
}
```
