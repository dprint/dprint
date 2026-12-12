#!/usr/bin/env -S deno run -A
// Used by the Release workflow (release.ts). Bumps the version and pushes the
// bump commit to main, unless the current version has no tag yet, which means
// an earlier attempt to release it didn't finish (ex. verification failed and
// the fix was merged afterwards). In that case main is released as-is so the
// version isn't skipped.
//
// The tag isn't created here. It's created when the release is published at
// the end of the "Release build and publish" workflow (publish.ts), after
// everything has been verified.
//
// Usage: ./release_prepare.ts <patch|minor>
import $ from "jsr:@david/dax@0.45.0";
import { CargoToml } from "jsr:@dprint/automation@0.10.2";

const kind = Deno.args[0];
if (kind !== "patch" && kind !== "minor") {
  throw new Error(`Expected "patch" or "minor", but got: ${kind}`);
}

const rootDir = $.path(import.meta.url).parentOrThrow().parentOrThrow().parentOrThrow();
const cargoToml = new CargoToml(rootDir.join("crates/dprint/Cargo.toml"));
const currentVersion = cargoToml.version();

if (await tagExists(currentVersion)) {
  cargoToml.bumpCargoTomlVersion(kind);
  const newVersion = cargoToml.version();
  $.logStep(`Bumping ${currentVersion} to ${newVersion}...`);
  await $`cargo update --workspace`.cwd(rootDir);
  await $`git add .`.cwd(rootDir);
  await $`git commit -m ${newVersion}`.cwd(rootDir);
  await $`git push origin HEAD:main`.cwd(rootDir);
} else {
  $.logWarn(
    `Version ${currentVersion} was never tagged, so releasing it without a ${kind} bump.`,
  );
}

$.logStep(`Releasing ${cargoToml.version()}`);

async function tagExists(tag: string) {
  const output = await $`git ls-remote --tags origin refs/tags/${tag}`.cwd(rootDir).text();
  return output.trim().length > 0;
}
