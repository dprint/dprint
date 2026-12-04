---
title: Dockerfile Plugin
description: Documentation on the Dockerfile code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Formats [Dockerfiles](https://docs.docker.com/engine/reference/builder), and Containerfiles, which Podman and Buildah use.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add dockerfile
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"dockerfile"` property to add configuration:

```json
{
  "dockerfile": {
    // dockerfile config goes here
  },
  "plugins": [
    "npm:@dprint/dockerfile@x.x.x"
  ]
}
```

## Matched files

By default, the plugin formats files named `Dockerfile` or `Containerfile`, and files with a `.dockerfile`, `.Dockerfile`, `.containerfile` or `.Containerfile` extension (ex. `app.Dockerfile`).

To also format files like `Dockerfile.dev` or `Containerfile.prod`, add an association. Associations are added to the default matches, so they don't need to be repeated:

```json
{
  "dockerfile": {
    "associations": ["**/Dockerfile.*", "**/Containerfile.*"]
  }
}
```
