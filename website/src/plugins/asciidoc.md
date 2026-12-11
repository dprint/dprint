---
title: AsciiDoc Plugin
description: Documentation on the AsciiDoc code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Formats AsciiDoc files (`.adoc` and `.asciidoc`).

AsciiDoc gives meaning to almost every line, so the plugin reads a document the way [Asciidoctor](https://asciidoctor.org) does and only changes what Asciidoctor reads the same either way: trailing whitespace, runs of blank lines, and the spacing after the markers of section titles and list items and between the name and value of an attribute entry. The text of paragraphs and the contents of listing, literal, passthrough and table blocks are kept as they are.

The code in source blocks (ex. `[source,rust]` followed by a `----` block) is formatted with the dprint plugin for its language, when there's one in your configuration.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add asciidoc
```

This will update your config file to have an entry for the plugin. Then optionally specify an `"asciidoc"` property to add configuration:

```jsonc
{
  "asciidoc": {
    // asciidoc config goes here
  },
  "plugins": [
    "npm:@dprint/asciidoc@x.x.x"
  ]
}
```

A `// dprint-ignore` comment leaves the block below it as it is, and the lines between `// dprint-ignore-start` and `// dprint-ignore-end` comments are left as they are.
