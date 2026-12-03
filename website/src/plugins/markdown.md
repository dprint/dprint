---
title: Markdown Plugin
description: Documentation on the Markdown code formatting plugin for dprint.
layout: layouts/plugin.njk
---

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add markdown
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"markdown"` property to add configuration:

```json
{
  "markdown": {
    // markdown config goes here
  },
  "plugins": [
    "npm:@dprint/markdown@x.x.x"
  ]
}
```

## Code block formatters

Code blocks are formatted based on the other provided plugins. For example, if you wish to format JSON, TypeScript, and JavaScript code blocks, then ensure those plugins are also specified in the list of plugins to use.

```json
{
  "plugins": [
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/json@x.x.x",
    "npm:@dprint/markdown@x.x.x"
  ]
}
```

## YAML front matter

Start the file with `---`, put the YAML on the next line without a blank line, and close the block with `---` or `...`.

If a YAML plugin is configured, dprint uses it to format the front matter. With [Pretty YAML](/plugins/pretty_yaml/), set `yaml.printWidth` to control YAML wrapping. Markdown's paragraph wrapping applies to the document body.

With only the Markdown plugin, the YAML keeps its line layout. Formatting can still trim trailing whitespace and normalize the closing delimiter to `---`.

To preserve the file byte for byte, [exclude it from formatting](/config/#excludes) or put `<!-- dprint-ignore-file -->` immediately after the closing `---`. The `<!-- dprint-ignore -->` comment applies to the next Markdown block in the body.

## Ignore Comments

Use an ignore comment:

<!-- dprint-ignore -->

```md
<!-- dprint-ignore -->
Some              text
```

Or a range ignore:

<!-- dprint-ignore -->

```md
<!-- dprint-ignore-start -->

Some    text

* other    text
*           testing

<!-- dprint-ignore-end -->
```
