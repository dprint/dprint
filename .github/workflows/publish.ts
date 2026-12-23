#!/usr/bin/env -S deno run -A
import { artifact, defineMatrix, expr, job, step, workflow } from "jsr:@david/gagen@0.6.0";

// Builds, verifies, and publishes the version on main. This is started by the
// Release workflow (release.ts) after it pushes the version bump commit, so
// this run's commit (github.sha) is the commit being released, which is what
// the build provenance and npm provenance name. Everything is verified before
// anything is tagged or published:
//
// 1. prepare: reads the version and fails if it was already tagged
// 2. ci: runs the CI workflow on this commit, which tests it, builds the
//    release artifacts, and drafts the GitHub release
// 3. build-npm, test-npm, verify-cargo: build the npm packages from the
//    release artifacts and test installing them, and dry run the cargo publish
// 4. publish: waits for approval in the "release" environment, then publishes
//    the GitHub release (which creates the tag), the crate, and the npm
//    packages, in that order
//
// If it fails before publishing, merge the fix and run this workflow on main
// to release the same version again. If publishing fails partway, use "Re-run
// failed jobs", which skips whatever was already published.
//
// This stays in publish.ts because npm and crates.io trusted publishing are
// configured for publish.generated.yml.

const isDprintRepo = "github.repository == 'dprint/dprint'";
const isMain = "github.ref == 'refs/heads/main'";
const npmDist = artifact("npm-dist");

// === prepare job ===

const prepareStep = step({
  name: "Resolve version",
  id: "prepare",
  run: [
    `version="$(sed -n 's/^version = "\\(.*\\)"$/\\1/p' crates/dprint/Cargo.toml | head -n 1)"`,
    `if [ -z "$version" ]; then`,
    `  echo "::error::Could not find the version in crates/dprint/Cargo.toml"`,
    `  exit 1`,
    `fi`,
    `if [ -n "$(git ls-remote --tags origin "refs/tags/$version")" ]; then`,
    `  echo "::error::$version is already tagged. Run the Release workflow to release a new version, or use \\"Re-run failed jobs\\" to finish publishing $version."`,
    `  exit 1`,
    `fi`,
    `echo "Releasing $version from $GITHUB_SHA"`,
    `echo "version=$version" >> "$GITHUB_OUTPUT"`,
    `echo "sha=$GITHUB_SHA" >> "$GITHUB_OUTPUT"`,
  ],
  outputs: ["version", "sha"] as const,
});

const prepareJob = job("prepare", {
  runsOn: "ubuntu-latest",
  if: `${isDprintRepo} && ${isMain}`,
  timeoutMinutes: 5,
  permissions: { contents: "read" },
  steps: step(
    { name: "Checkout", uses: "actions/checkout@v7", with: { "persist-credentials": false } },
    prepareStep,
  ),
  outputs: {
    version: prepareStep.outputs.version,
    sha: prepareStep.outputs.sha,
  },
});

const version = prepareJob.outputs.version;
const releaseSha = prepareJob.outputs.sha;
const checkoutRelease = {
  name: "Checkout",
  uses: "actions/checkout@v7",
  with: { ref: releaseSha, "persist-credentials": false },
};

// === ci job ===

const ciJob = job("ci", {
  needs: [prepareJob],
  uses: "./.github/workflows/ci.generated.yml",
  with: {
    release: true,
    ref: releaseSha,
    version,
  },
  secrets: {
    APPLE_CERTIFICATE_BASE64: expr("secrets.APPLE_CERTIFICATE_BASE64"),
    APPLE_CERTIFICATE_PASSWORD: expr("secrets.APPLE_CERTIFICATE_PASSWORD"),
    APPLE_API_KEY_BASE64: expr("secrets.APPLE_API_KEY_BASE64"),
    APPLE_API_KEY_ID: expr("secrets.APPLE_API_KEY_ID"),
    APPLE_API_ISSUER_ID: expr("secrets.APPLE_API_ISSUER_ID"),
    SIGNPATH_API_TOKEN: expr("secrets.SIGNPATH_API_TOKEN"),
    SIGNPATH_ORGANIZATION_ID: expr("secrets.SIGNPATH_ORGANIZATION_ID"),
  },
  // the most any job in the CI workflow needs (see its build and draft_release jobs)
  permissions: {
    actions: "read",
    contents: "write",
    "id-token": "write",
    attestations: "write",
    "artifact-metadata": "write",
  },
});

// === verify-cargo job ===

const verifyCargoJob = job("verify-cargo", {
  name: "cargo publish (dry run)",
  needs: [prepareJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 30,
  permissions: { contents: "read" },
  steps: step(
    checkoutRelease,
    { uses: "dsherret/rust-toolchain-file@v1" },
    {
      name: "Cargo publish (dry run)",
      run: [
        "cd crates/dprint",
        "cargo publish --dry-run --locked",
      ],
    },
  ),
});

// === build-npm job ===

const buildNpmJob = job("build-npm", {
  name: "npm build",
  needs: [prepareJob, ciJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 30,
  permissions: { contents: "read" },
  steps: step(
    checkoutRelease,
    { uses: "denoland/setup-deno@v2" },
    {
      name: "Download release artifacts",
      uses: "actions/download-artifact@v8",
      with: { pattern: "*-artifacts", path: "release-zips", "merge-multiple": true },
    },
    { name: "Build npm packages", run: "deno run -A deployment/npm/build.ts --zips-dir release-zips" },
    { name: "Tar npm dist (preserves permissions)", run: "tar cf deployment/npm/dist.tar -C deployment/npm --exclude='node_modules' dist" },
    // kept around long enough to approve the release
    npmDist.upload({ path: "deployment/npm/dist.tar", retentionDays: 7 }),
  ),
});

// === test-npm job ===

const testMatrix = defineMatrix({
  runner: ["ubuntu-latest", "macos-latest", "windows-latest"],
});

const testNpmJob = job("test-npm", {
  name: `npm test (${testMatrix.runner})`,
  needs: [prepareJob, buildNpmJob],
  runsOn: testMatrix.runner,
  timeoutMinutes: 45,
  permissions: { contents: "read" },
  strategy: { matrix: testMatrix, failFast: false },
  defaults: { run: { shell: "bash" } },
  steps: step(
    checkoutRelease,
    { name: "Install Node", uses: "actions/setup-node@v7", with: { "node-version": "24.x" } },
    npmDist.download({ dirPath: "deployment/npm" }),
    { name: "Extract npm dist", run: "tar xf deployment/npm/dist.tar -C deployment/npm" },
    {
      name: "Write Verdaccio config",
      run: `mkdir -p "${expr("runner.temp")}/verdaccio/storage"
cat > "${expr("runner.temp")}/verdaccio/config.yaml" << 'HEREDOC'
storage: ./storage
uplinks: {}
packages:
  '@dprint/*':
    access: $all
    publish: $all
  'dprint':
    access: $all
    publish: $all
  '**':
    access: $all
    publish: $all
max_body_size: 200mb
log: { type: stdout, format: pretty, level: warn }
HEREDOC`,
    },
    {
      name: "Start Verdaccio",
      run: `npx verdaccio@6 \\
  --config "${expr("runner.temp")}/verdaccio/config.yaml" --listen 4873 &
for i in $(seq 1 30); do
  if curl -s http://localhost:4873/-/ping > /dev/null 2>&1; then
    echo "Verdaccio is ready"
    break
  fi
  sleep 1
done`,
    },
    {
      name: "Configure npm to use Verdaccio",
      run: [
        "npm config set registry http://localhost:4873/",
        "npm config set //localhost:4873/:_authToken dummy-token",
      ],
    },
    {
      name: "Publish packages to Verdaccio",
      id: "publish-verdaccio",
      run: `DIST_DIR="deployment/npm/dist"
for pkg_dir in "$DIST_DIR"/@dprint/*/; do
  echo "Publishing $(basename "$pkg_dir") to Verdaccio..."
  (cd "$pkg_dir" && npm publish --registry http://localhost:4873/)
done
echo "Publishing dprint to Verdaccio..."
(cd "$DIST_DIR/dprint" && npm publish --registry http://localhost:4873/)
VERSION=$(node -p "require('./$DIST_DIR/dprint/package.json').version")
echo "version=$VERSION" >> "$GITHUB_OUTPUT"`,
    },
    {
      name: "Test npm install dprint",
      run: `TEST_DIR="${expr("runner.temp")}/npm-test"
mkdir -p "$TEST_DIR"
cd "$TEST_DIR"
npm init -y
EXPECTED_VERSION="dprint ${expr("steps.publish-verdaccio.outputs.version")}"
npm install dprint@${expr("steps.publish-verdaccio.outputs.version")}
ACTUAL="$(npx dprint -v)"
echo "$ACTUAL"
[ "$ACTUAL" = "$EXPECTED_VERSION" ] || { echo "Version mismatch: expected '$EXPECTED_VERSION', got '$ACTUAL'"; exit 1; }`,
    },
    {
      name: "Test dprint via bin.cjs fallback",
      run: [
        `cd "${expr("runner.temp")}/npm-test"`,
        "node node_modules/dprint/bin.cjs -v",
      ],
    },
    {
      name: "Test dprint via simulated readonly file system",
      run: `TEST_DIR="${expr("runner.temp")}/readonly-test"
mkdir -p "$TEST_DIR"
cd "$TEST_DIR"
npm init -y
npm install dprint@${expr("steps.publish-verdaccio.outputs.version")}
rm -f node_modules/dprint/dprint*
DPRINT_SIMULATED_READONLY_FILE_SYSTEM=1 node node_modules/dprint/bin.cjs -v`,
    },
    {
      name: "Test npm global install dprint",
      run: `EXPECTED_VERSION="dprint ${expr("steps.publish-verdaccio.outputs.version")}"
npm install -g dprint@${expr("steps.publish-verdaccio.outputs.version")}
ACTUAL="$(dprint -v)"
echo "$ACTUAL"
[ "$ACTUAL" = "$EXPECTED_VERSION" ] || { echo "Version mismatch: expected '$EXPECTED_VERSION', got '$ACTUAL'"; exit 1; }
# verify the global bin entry points directly at the native binary, not bin.cjs
if [ "$RUNNER_OS" = "Windows" ]; then
  DPRINT_CMD="$(npm prefix -g)/dprint.cmd"
  grep -q "bin.cjs" "$DPRINT_CMD" && { echo "ERROR: dprint.cmd still points to bin.cjs"; exit 1; }
  echo "dprint.cmd correctly points to native binary"
else
  DPRINT_LINK="$(which dprint)"
  LINK_TARGET="$(readlink "$DPRINT_LINK")"
  echo "dprint symlink target: $LINK_TARGET"
  echo "$LINK_TARGET" | grep -q "bin.cjs" && { echo "ERROR: dprint symlink still points to bin.cjs"; exit 1; }
  echo "dprint symlink correctly points to native binary"
fi
npm uninstall -g dprint`,
    },
    {
      name: "Test npm global install dprint (--ignore-scripts)",
      run: `EXPECTED_VERSION="dprint ${expr("steps.publish-verdaccio.outputs.version")}"
npm install -g --ignore-scripts dprint@${expr("steps.publish-verdaccio.outputs.version")}
ACTUAL="$(dprint -v)"
echo "$ACTUAL"
[ "$ACTUAL" = "$EXPECTED_VERSION" ] || { echo "Version mismatch: expected '$EXPECTED_VERSION', got '$ACTUAL'"; exit 1; }
npm uninstall -g dprint`,
    },
  ),
});

// === publish job ===

// Everything has been built and verified at this point. The job runs in the
// "release" environment, which requires approval, so nothing is published or
// tagged until the release is approved, and the npm and crates.io trusted
// publishers can be restricted to this environment. Rejecting it leaves the
// version untagged and unpublished.
//
// It's a single job so one approval covers everything. Each step skips what
// was already published so a failed run can be re-run. The GitHub release goes
// first so that once anything is published the version is tagged, which stops
// it from being released again from a different commit.
const publishJob = job("publish", {
  name: "publish",
  needs: [prepareJob, ciJob, buildNpmJob, testNpmJob, verifyCargoJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 30,
  environment: "release",
  // actions: reading the environment's protection rules. id-token: crates.io
  // and npm trusted publishing
  permissions: { contents: "read", actions: "read", "id-token": "write" },
  steps: step(
    {
      // GitHub creates a missing environment without any protection rules, so
      // this fails closed when nothing required an approval
      name: "Ensure the release was approved",
      env: { GH_TOKEN: expr("secrets.GITHUB_TOKEN") },
      run: [
        `rules="$(gh api "repos/$GITHUB_REPOSITORY/environments/release" --jq '[.protection_rules[].type] | join(",")')"`,
        `echo "release environment protection rules: $rules"`,
        `case ",$rules," in`,
        `  *,required_reviewers,*) echo "Publishing ${version}" ;;`,
        `  *) echo "The release environment must require reviewers."; exit 1 ;;`,
        `esac`,
      ],
    },
    {
      // Uses the bot's PAT because events caused by the workflow token don't
      // start other workflows, and the website deploys when a release is
      // published.
      name: "Publish GitHub release",
      env: { GH_TOKEN: expr("secrets.GH_DPRINTBOT_PAT"), VERSION: version },
      run: [
        `is_draft="$(gh release view "$VERSION" --repo "$GITHUB_REPOSITORY" --json isDraft --jq .isDraft)"`,
        `if [ "$is_draft" = "true" ]; then`,
        `  gh release edit "$VERSION" --repo "$GITHUB_REPOSITORY" --draft=false`,
        `else`,
        `  echo "Already published."`,
        `fi`,
      ],
    },
    checkoutRelease,
    { uses: "dsherret/rust-toolchain-file@v1" },
    { uses: "rust-lang/crates-io-auth-action@v1", id: "auth" },
    {
      name: "Cargo publish",
      env: { CARGO_REGISTRY_TOKEN: expr("steps.auth.outputs.token") },
      run: [
        "cd crates/dprint",
        `if ! output="$(cargo publish --locked 2>&1)"; then`,
        `  echo "$output"`,
        `  echo "$output" | grep -q "already exists" || exit 1`,
        `  echo "Already published."`,
        `else`,
        `  echo "$output"`,
        `fi`,
      ],
    },
    { uses: "denoland/setup-deno@v2" },
    { name: "Install Node", uses: "actions/setup-node@v7", with: { "node-version": "24.x", "registry-url": "https://registry.npmjs.org" } },
    npmDist.download({ dirPath: "deployment/npm" }),
    { name: "Extract npm dist", run: "tar xf deployment/npm/dist.tar -C deployment/npm" },
    { name: "Publish to npm", run: "deno run -A deployment/npm/build.ts --publish-only" },
  ),
});

// === generate ===

workflow({
  name: "Release build and publish",
  on: {
    // started by the Release workflow (release.ts), or directly on main to
    // release the current version again after a failed attempt
    workflow_dispatch: {},
  },
  permissions: {},
  // one release at a time. Not cancelled so a release waiting for approval
  // isn't replaced by a new run.
  concurrency: { group: "release", cancelInProgress: false },
  jobs: [
    prepareJob,
    ciJob,
    verifyCargoJob,
    buildNpmJob,
    testNpmJob,
    publishJob,
  ],
}).writeOrLint({
  filePath: new URL("./publish.generated.yml", import.meta.url),
  header: "# GENERATED BY ./publish.ts -- DO NOT DIRECTLY EDIT",
});
