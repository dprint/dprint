#!/usr/bin/env -S deno run -A
import $ from "jsr:@david/dax@0.45.0";
import { conditions, defineMatrix, expr, type ExpressionValue, fromJSON, isLinting, job, step, workflow } from "jsr:@david/gagen@0.6.0";

enum OperatingSystem {
  Mac = "macos-latest",
  MacX86 = "macos-15-intel",
  Windows = "windows-latest",
  WindowsArm = "windows-11-arm",
  Linux = "ubuntu-22.04",
  LinuxArm = "ubuntu-24.04-arm",
}

interface ProfileData {
  os: OperatingSystem;
  target: string;
  /**
   * Also run for pull requests. Every other target only runs on main, for
   * releases, and for pull requests with the full CI label.
   */
  pr?: boolean;
  runTests?: boolean;
  /** Build using cross. */
  cross?: boolean;
  /**
   * Run the wasm plugin smoke tests under cross's emulator. Only for cross
   * targets that cross is able to run binaries for.
   */
  crossTest?: boolean;
  /**
   * Build by running cargo directly inside this Docker image. Used for targets
   * cross doesn't provide an image for (e.g. riscv64gc/powerpc64le musl), where the image
   * already bundles the toolchain.
   */
  muslCrossImage?: string;
  /**
   * Build the release binary with cargo-zigbuild targeting this glibc version
   * so the published binary runs on older distros regardless of the runner's
   * glibc (dprint/dprint#796).
   */
  zigbuildGlibc?: string;
}

const profileDataItems: ProfileData[] = [{
  os: OperatingSystem.MacX86,
  target: "x86_64-apple-darwin",
  runTests: true,
}, {
  os: OperatingSystem.Mac,
  target: "aarch64-apple-darwin",
  pr: true,
  runTests: true,
}, {
  os: OperatingSystem.Windows,
  target: "x86_64-pc-windows-msvc",
  pr: true,
  runTests: true,
}, {
  os: OperatingSystem.WindowsArm,
  target: "aarch64-pc-windows-msvc",
  runTests: true,
}, {
  // glibc 2.17 matches Rust's own minimum for this target (CentOS 7+)
  os: OperatingSystem.Linux,
  target: "x86_64-unknown-linux-gnu",
  pr: true,
  runTests: true,
  zigbuildGlibc: "2.17",
}, {
  os: OperatingSystem.Linux,
  target: "x86_64-unknown-linux-musl",
}, {
  os: OperatingSystem.LinuxArm,
  target: "aarch64-unknown-linux-gnu",
  runTests: true,
  zigbuildGlibc: "2.17",
}, {
  os: OperatingSystem.LinuxArm,
  target: "aarch64-unknown-linux-musl",
}, {
  os: OperatingSystem.Linux,
  target: "riscv64gc-unknown-linux-gnu",
  cross: true,
  crossTest: true,
}, {
  // cross has no riscv64gc musl image, so build directly in the prebuilt
  // rust-musl-cross toolchain image instead (see the musl image build step).
  os: OperatingSystem.Linux,
  target: "riscv64gc-unknown-linux-musl",
  muslCrossImage: "ghcr.io/rust-cross/rust-musl-cross:riscv64gc-musl",
}, {
  // s390x (IBM Z): built with cross. Cranelift has a native s390x backend, so
  // no Pulley fallback is needed. This is the only big-endian target.
  os: OperatingSystem.Linux,
  target: "s390x-unknown-linux-gnu",
  cross: true,
  crossTest: true,
}, {
  os: OperatingSystem.Linux,
  target: "loongarch64-unknown-linux-gnu",
  cross: true,
  crossTest: true,
}, {
  os: OperatingSystem.Linux,
  target: "loongarch64-unknown-linux-musl",
  cross: true,
  crossTest: true,
}, {
  // ppc64le: built with cross. Cranelift has no native ppc64 backend, so this
  // compiles to wasmtime's portable Pulley bytecode (see the `use_pulley` cfg in
  // crates/dprint/build.rs).
  os: OperatingSystem.Linux,
  target: "powerpc64le-unknown-linux-gnu",
  cross: true,
  crossTest: true,
}, {
  // cross has no powerpc64le musl image, so build directly in the prebuilt
  // rust-musl-cross toolchain image instead (see the musl image build step).
  os: OperatingSystem.Linux,
  target: "powerpc64le-unknown-linux-musl",
  muslCrossImage: "ghcr.io/rust-cross/rust-musl-cross:powerpc64le-musl",
}, {
  // android (Termux): built with cross using its built-in NDK image. The
  // sandbox lacks the signal-based trap handling native code relies on, so it
  // compiles to wasmtime's portable Pulley bytecode (see the `use_pulley` cfg in
  // crates/dprint/build.rs).
  os: OperatingSystem.Linux,
  target: "aarch64-linux-android",
  cross: true,
  crossTest: true,
}, {
  os: OperatingSystem.Linux,
  target: "x86_64-linux-android",
  cross: true,
  crossTest: true,
}, {
  // freebsd: built with cross against its FreeBSD 13 sysroot.
  os: OperatingSystem.Linux,
  target: "x86_64-unknown-freebsd",
  cross: true,
}, {
  // aarch64 freebsd is a tier 3 Rust target with no prebuilt std, so cross
  // builds std from source (see the build-std setup step).
  os: OperatingSystem.Linux,
  target: "aarch64-unknown-freebsd",
  cross: true,
}];

const profiles = profileDataItems.map(profile => {
  const isWindowsProfile = profile.os === OperatingSystem.Windows || profile.os === OperatingSystem.WindowsArm;
  return {
    ...profile,
    isWindows: isWindowsProfile,
    zipChecksumEnvVarName: `ZIP_CHECKSUM_${profile.target.toUpperCase().replaceAll("-", "_")}`,
    get unsignedArtifactIdOutputName() {
      if (!isWindowsProfile) {
        throw new Error("Check for windows before accessing.");
      }
      return `UNSIGNED_ARTIFACT_ID_${profile.target.toUpperCase().replaceAll("-", "_")}`;
    },
    artifactsName: `${profile.target}-artifacts`,
    zipFileName: `dprint-${profile.target}.zip`,
    get installerFileName() {
      if (profile.target !== "x86_64-pc-windows-msvc") {
        throw new Error("Check for windows x86_64 before accessing.");
      }
      return `dprint-${profile.target}-installer.exe`;
    },
  };
});

// set when the release workflow (publish.ts) calls this workflow to build and
// test the release commit before anything is tagged or published
const isRelease = expr("inputs.release").equals(true);
const isNotRelease = isRelease.not();
// set when manually testing SignPath Windows signing via workflow_dispatch
// using SignPath's self-signed test-signing policy
const isTestWindowsSigning = expr("github.event_name").equals("workflow_dispatch")
  .and(expr("inputs.test_windows_signing").equals(true));
const isNotTestWindowsSigning = isTestWindowsSigning.not();
const isWindowsSigning = isRelease.or(isTestWindowsSigning);
const windowsSigningPolicy = isRelease.then("release-signing").else("test-signing");
// the commit to build, which for a release is the version bump commit pushed
// after the release workflow started. Empty otherwise, which checks out the
// commit that triggered the run.
const checkoutRef = expr("inputs.ref");
// adding this label to a PR runs everything that runs on main
const fullCiLabel = "ci:full";
const isFullCi = conditions.isPr().not().or(conditions.hasPrLabel(fullCiLabel));

const matrixEntries = profileDataItems.map(profile => ({
  os: profile.os as string,
  run_tests: (profile.runTests ?? false).toString(),
  target: profile.target,
  cross: (profile.cross ?? false).toString(),
  cross_test: (profile.crossTest ?? false).toString(),
  musl_image: profile.muslCrossImage ?? "",
  zigbuild_glibc: profile.zigbuildGlibc ?? "",
  // build and test through cargo-zigbuild for zigbuild targets so the test
  // suite links (and runs) binaries the same way as the published ones
  cargo: profile.zigbuildGlibc != null ? "cargo-zigbuild" : "cargo",
  cargo_target: profile.zigbuildGlibc != null ? `${profile.target}.${profile.zigbuildGlibc}` : profile.target,
}));
// only used for the typed `matrix.<key>` expressions -- the job's matrix is
// chosen when the workflow runs (see `buildJobMatrix`)
const matrix = defineMatrix({ include: matrixEntries });
// PRs only build the targets marked with `pr`. The matrix is picked with an
// expression rather than by skipping steps so the other targets don't take
// up runners, which is what slows CI down when several runs are queued.
const prTargets = new Set(profileDataItems.filter(profile => profile.pr).map(profile => profile.target));
const windowsEntries = matrixEntries.filter(entry => entry.os === OperatingSystem.Windows || entry.os === OperatingSystem.WindowsArm);
const buildJobMatrix = {
  include: fromJSON(
    isTestWindowsSigning
      .then(JSON.stringify(windowsEntries))
      .else(
        isFullCi
          .then(JSON.stringify(matrixEntries))
          .else(JSON.stringify(matrixEntries.filter(entry => prTargets.has(entry.target)))),
      ),
  ),
};

const runTests = matrix.run_tests.equals("true");
const isCross = matrix.cross.equals("true");
const isMuslImage = matrix.musl_image.notEquals("");
const isZigbuild = matrix.zigbuild_glibc.notEquals("");
const isLinuxGnu = matrix.target.equals("x86_64-unknown-linux-gnu");
const isMac = matrix.os.equals(OperatingSystem.Mac).or(matrix.os.equals(OperatingSystem.MacX86));
const isWindows = matrix.os.equals(OperatingSystem.Windows).or(matrix.os.equals(OperatingSystem.WindowsArm));

// === build job ===

const checkout = step({
  name: "Checkout",
  uses: "actions/checkout@v7",
  with: { ref: checkoutRef, "persist-credentials": false },
});
const setupDeno = step({
  uses: "denoland/setup-deno@v2",
  with: {
    "deno-version": "canary",
  },
});
const setupRust = step({
  uses: "dsherret/rust-toolchain-file@v1",
}, {
  uses: "Swatinem/rust-cache@v2",
  with: { key: matrix.target },
}, {
  name: "Setup (Linux x86_64-musl)",
  if: matrix.target.equals("x86_64-unknown-linux-musl"),
  run: [
    "sudo apt update",
    "sudo apt install musl musl-dev musl-tools",
    "rustup target add x86_64-unknown-linux-musl",
  ],
}, {
  name: "Setup (Linux aarch64)",
  if: matrix.target.equals("aarch64-unknown-linux-gnu"),
  run: [
    "sudo apt update",
    "sudo apt install gcc-aarch64-linux-gnu",
    "rustup target add aarch64-unknown-linux-gnu",
  ],
}, {
  name: "Setup (Linux aarch64-musl)",
  if: matrix.target.equals("aarch64-unknown-linux-musl"),
  run: [
    "sudo apt update",
    "sudo apt install musl musl-dev musl-tools",
    "rustup target add aarch64-unknown-linux-musl",
  ],
}, {
  name: "Setup cross",
  if: isCross,
  run: "cargo install cross --git https://github.com/cross-rs/cross --rev 36c0d7810ddde073f603c82d896c2a6c886ff7a4",
}, {
  // aarch64 freebsd has no prebuilt std, so have cross build it from source.
  // -Zbuild-std is nightly only, so RUSTC_BOOTSTRAP allows it on the pinned
  // stable toolchain in order to build with the same compiler as every other
  // target. cross refuses build-std on a non-nightly rustup toolchain, so it's
  // told the toolchain is custom, which means it won't install rust-src itself.
  name: "Setup build-std (aarch64 FreeBSD)",
  if: matrix.target.equals("aarch64-unknown-freebsd"),
  run: [
    "rustup component add rust-src",
    `echo "RUSTC_BOOTSTRAP=1" >> $GITHUB_ENV`,
    `echo "CROSS_CUSTOM_TOOLCHAIN=1" >> $GITHUB_ENV`,
    `echo "CROSS_BUILD_STD=true" >> $GITHUB_ENV`,
    `echo "CROSS_BUILD_ENV_PASSTHROUGH=RUSTC_BOOTSTRAP" >> $GITHUB_ENV`,
  ],
}, {
  name: "Setup zig",
  if: isZigbuild,
  uses: "mlugg/setup-zig@v2",
  with: { version: "0.15.1" },
}, {
  name: "Setup cargo-zigbuild",
  if: isZigbuild,
  run: "cargo install cargo-zigbuild --locked --version 0.23.0",
}).dependsOn(checkout).comesAfter(setupDeno);

const cargoVetVersion = "0.10.5";
const cacheCargoVet = step({
  name: "Cache cargo-vet",
  id: "cache_cargo_vet",
  uses: "actions/cache@v5",
  with: {
    path: "~/.cargo/bin/cargo-vet",
    key: `cargo-vet-${cargoVetVersion}-${matrix.os}-${matrix.target}`,
  },
  outputs: ["cache-hit"] as const,
});

const lint = step.if(isLinuxGnu)(
  step({
    name: "Clippy",
    run: "cargo clippy",
  }).dependsOn(setupRust),
  step(
    cacheCargoVet,
    {
      name: "Install cargo-vet",
      if: cacheCargoVet.outputs["cache-hit"].notEquals("true"),
      run: `cargo install cargo-vet --locked --version ${cargoVetVersion}`,
    },
    {
      name: "Cargo vet",
      run: "cargo vet --locked",
    },
  ).dependsOn(setupRust),
  step({
    uses: "dprint/check@v2",
    with: {
      cache: true,
    },
  }).dependsOn(setupDeno),
  step({
    name: "Lint CI Generation",
    run: [
      "./.github/workflows/ci.ts --lint",
      "./.github/workflows/publish.ts --lint",
      "./.github/workflows/publish_crate_core.ts --lint",
      "./.github/workflows/publish_crate_dev.ts --lint",
      "./.github/workflows/website.ts --lint",
      "./.github/workflows/release.ts --lint",
    ],
  }).dependsOn(setupDeno),
);

const aarch64LinkerEnv = {
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER: "aarch64-linux-gnu-gcc",
};

// Builds inside the rust-musl-cross image, which bundles the toolchain and runs
// as root (so it can install the pinned toolchain into its own /root/.rustup --
// the reason this can't go through cross, which runs as the non-root host user).
// The build output is then chown'd back so later steps can read/zip it.
function muslImageRun(releaseArgs: string): string[] {
  // the image bundles rust-std for its own toolchain, but rust-toolchain.toml
  // pins a different one, so add the target's std to the pinned toolchain first
  const build = `rustup target add ${matrix.target} && cargo build -p dprint --locked --target ${matrix.target}${releaseArgs}`;
  return [
    `docker run --rm -v "$GITHUB_WORKSPACE":/home/rust/src -w /home/rust/src ${matrix.musl_image} bash -c "${build}"`,
    `sudo chown -R "$(id -u):$(id -g)" "$GITHUB_WORKSPACE/target"`,
  ];
}

// Verifies the binary only requires symbols up to the targeted glibc version
// so a too-new requirement never makes it into a release (dprint/dprint#796).
function glibcCheckRun(profileDir: "debug" | "release"): string[] {
  return [
    `max_glibc=$(objdump -T target/${matrix.target}/${profileDir}/dprint | grep -oE 'GLIBC_[0-9]+\\.[0-9]+' | sed 's/GLIBC_//' | sort -uV | tail -1)`,
    `echo "Binary requires glibc $max_glibc (max allowed: ${matrix.zigbuild_glibc})"`,
    `test "$(printf '%s\\n%s\\n' "$max_glibc" "${matrix.zigbuild_glibc}" | sort -V | tail -1)" = "${matrix.zigbuild_glibc}"`,
  ];
}

// Only for the targets that don't run the test suite. The ones that do get
// their debug build from the test build instead (see `testBuildRun`), since a
// `-p dprint` build resolves different features than the tests do and so
// none of it would be reused.
// Skipped for releases since only the release build is published, and the
// cross tests build what they need themselves.
const buildDebug = step.if(isNotRelease.and(isNotTestWindowsSigning)).dependsOn(setupRust)({
  name: "Build (Debug)",
  if: runTests.not().and(isCross.not()).and(isMuslImage.not()),
  env: aarch64LinkerEnv,
  run: `cargo build -p dprint --locked --target ${matrix.target}`,
}, {
  name: "Build cross (Debug)",
  if: isCross,
  run: `cross build -p dprint --locked --target ${matrix.target}`,
}, {
  name: "Build musl image (Debug)",
  if: isMuslImage,
  run: muslImageRun(""),
});

// Builds everything the test step needs in a single invocation: the test
// binaries along with the dprint and test-process-plugin executables the tests
// spawn. This uses the same flags as the test step so cargo resolves the same
// features (ones from dev-dependencies and `--all-features` included), which
// leaves the test step with nothing to compile. Building the executables with
// `-p <name>` instead resolves fewer features, so cargo compiles them and
// their dependencies a second time.
function testBuildRun(): string {
  return `${matrix.cargo} build --locked --target ${matrix.cargo_target} --all-features --lib --bins --tests`;
}

// Also run for releases so nothing is tagged or published before the release
// commit passes them.
const tests = step.if(runTests.and(isNotTestWindowsSigning)).dependsOn(setupRust)(
  step({
    name: "Build tests (Debug)",
    run: testBuildRun(),
  }),
  step({
    // check the debug build too so PRs exercise the release toolchain
    // (the release build only runs for releases)
    name: "Check glibc requirement (Debug)",
    if: isZigbuild,
    run: glibcCheckRun("debug"),
  }),
  step({
    // verify the entitlements plist lets wasmtime compile and load cached
    // plugins under macOS hardened runtime on PRs too
    name: "Test hardened runtime (macOS Debug)",
    if: isMac,
    run: `./.github/scripts/sign_and_notarize_macos.sh --ad-hoc-smoke-test target/${matrix.target}/debug/dprint`,
  }),
  step({
    name: "Test (Debug)",
    run: `${matrix.cargo} test --locked --target ${matrix.cargo_target} --all-features`,
  }),
  step({
    name: "Test integration",
    if: isLinuxGnu,
    run: `./target/${matrix.target}/debug/dprint check`,
  }),
);

const buildRelease = step({
  name: "Build (Release)",
  if: isCross.not().and(isMuslImage.not()).and(isZigbuild.not()),
  env: aarch64LinkerEnv,
  run: `cargo build -p dprint --locked --target ${matrix.target} --release`,
}, {
  name: "Build cross (Release)",
  if: isCross,
  run: `cross build -p dprint --locked --target ${matrix.target} --release`,
}, {
  name: "Build musl image (Release)",
  if: isMuslImage,
  run: muslImageRun(" --release"),
}).dependsOn(setupRust);

// Runs the tests that compile and run a wasm plugin under cross's emulator for
// the cross targets it can run binaries for. No other job executes the Pulley
// interpreter (powerpc64le, loongarch64, android) or a big-endian host (s390x),
// so this is what catches a broken wasm runtime on those targets. The rest of
// the suite is skipped because it's slow under emulation and the process plugin
// tests can't spawn binaries for the target.
const crossTests = step({
  name: "Test wasm plugins (cross)",
  if: matrix.cross_test.equals("true"),
  run: `cross test -p dprint --locked --target ${matrix.target} -- should_format_single_file should_handle_wasm_plugin_erroring`,
}).dependsOn(buildDebug);

// Builds the published gnu binaries against an old glibc so they run on older
// distros (dprint/dprint#796) -- the runner's glibc doesn't matter with zigbuild.
const buildZigbuildRelease = step({
  name: "Build zigbuild (Release)",
  if: isZigbuild,
  run: `cargo zigbuild -p dprint --locked --target ${matrix.target}.${matrix.zigbuild_glibc} --release`,
}, {
  name: "Check glibc requirement (Release)",
  if: isZigbuild,
  run: glibcCheckRun("release"),
}).dependsOn(setupRust);

const buildJobOutputs: Record<string, ExpressionValue> = {};

const stageUnsignedWindowsBinary = step.dependsOn(buildRelease)({
  // upload-artifact with archive: false names the artifact after the file,
  // so include the target triple to prevent collisions across Windows arches
  name: "Stage unsigned binary for signing (Windows)",
  if: isWindows.and(isWindowsSigning),
  run: [
    `mkdir -p "$RUNNER_TEMP/signpath-dprint-in"`,
    `cp "target/${matrix.target}/release/dprint.exe" "$RUNNER_TEMP/signpath-dprint-in/dprint-${matrix.target}.exe"`,
  ],
});

const uploadUnsignedWindowsBinaries = step(
  ...profiles.filter(profile => profile.isWindows).map((profile) => {
    const uploadStep = step.dependsOn(stageUnsignedWindowsBinary)({
      name: `Upload unsigned binary for signing (${profile.target})`,
      id: `upload_unsigned_${profile.target.replaceAll("-", "_")}`,
      if: matrix.target.equals(profile.target).and(isWindowsSigning),
      uses: "actions/upload-artifact@v7",
      with: {
        path: `${expr("runner.temp")}/signpath-dprint-in/dprint-${profile.target}.exe`,
        archive: false,
        "retention-days": 1,
        "if-no-files-found": "error",
      },
      outputs: ["artifact-id"] as const,
    });
    buildJobOutputs[profile.unsignedArtifactIdOutputName] = uploadStep.outputs["artifact-id"];
    return uploadStep;
  }),
);

const signAndNotarizeMac = step.dependsOn(buildRelease)({
  name: "Sign and notarize (macOS)",
  if: isMac.and(isRelease),
  env: {
    APPLE_CERTIFICATE_BASE64: expr("secrets.APPLE_CERTIFICATE_BASE64"),
    APPLE_CERTIFICATE_PASSWORD: expr("secrets.APPLE_CERTIFICATE_PASSWORD"),
    APPLE_API_KEY_BASE64: expr("secrets.APPLE_API_KEY_BASE64"),
    APPLE_API_KEY_ID: expr("secrets.APPLE_API_KEY_ID"),
    APPLE_API_ISSUER_ID: expr("secrets.APPLE_API_ISSUER_ID"),
  },
  run: `./.github/scripts/sign_and_notarize_macos.sh target/${matrix.target}/release/dprint`,
});

function getPreReleaseStepForProfile(profile: typeof profiles[0]) {
  const result = step({
    name: `Pre-release (${profile.target})`,
    id: `pre_release_${profile.target.replaceAll("-", "_")}`,
    run: [
      `cd target/${profile.target}/release`,
      `zip -r ${profile.zipFileName} dprint`,
      `echo "ZIP_CHECKSUM=$(shasum -a 256 ${profile.zipFileName} | awk '{print $1}')" >> $GITHUB_OUTPUT`,
    ],
    outputs: ["ZIP_CHECKSUM"] as const,
  }).dependsOn(buildRelease).dependsOn(buildZigbuildRelease);
  if (profile.os === OperatingSystem.Mac || profile.os === OperatingSystem.MacX86) {
    return result.dependsOn(signAndNotarizeMac);
  } else {
    return result;
  }
}

// Windows targets are signed, packaged, and uploaded in the sign_windows_* jobs
const uploadArtifacts = step(
  ...profiles.filter(profile => !profile.isWindows).map((profile) => {
    const preReleaseStep = getPreReleaseStepForProfile(profile);
    buildJobOutputs[profile.zipChecksumEnvVarName] = preReleaseStep.outputs.ZIP_CHECKSUM;
    return step.dependsOn(preReleaseStep)({
      name: `Upload artifacts (${profile.target})`,
      if: matrix.target.equals(profile.target).and(isRelease),
      uses: "actions/upload-artifact@v7",
      with: {
        name: profile.artifactsName,
        path: `target/${profile.target}/release/${profile.zipFileName}`,
      },
    });
  }),
);

const installerTests = step.if(runTests.and(isNotTestWindowsSigning))(
  {
    name: "Test shell installer",
    run: [
      "cd website/src/assets",
      "chmod +x install.sh",
      "./install.sh",
    ],
  },
  {
    name: "Test powershell installer (Windows)",
    if: matrix.target.equals("x86_64-pc-windows-msvc"),
    shell: "pwsh",
    run: ["cd website/src/assets", "./install.ps1"],
  },
  {
    // a version with process.execve so the bin.cjs tests cover replacing the process
    name: "Install Node",
    uses: "actions/setup-node@v7",
    with: { "node-version": "24.x" },
  },
  {
    name: "Test npm",
    run: "node --test deployment/npm/install_api.test.cjs deployment/npm/bin.test.cjs",
  },
  // TODO: re-enable after the next release. build.ts downloads the release
  // artifacts for the given version, and the new powerpc64le zips won't exist
  // until a release includes them.
  // step({
  //   name: "Test npm",
  //   run: [
  //     "cd deployment/npm",
  //     "deno run -A build.ts 0.51.0",
  //   ],
  // }).dependsOn(setupDeno),
);

const buildJob = job("build", {
  name: matrix.target,
  runsOn: matrix.os,
  // releases run the tests and then the release build
  timeoutMinutes: 60,
  strategy: { matrix: buildJobMatrix },
  defaults: { run: { shell: "bash" } },
  permissions: {
    contents: "read",
  },
  env: {
    // disabled to reduce ./target size and generally it's slower enabled
    CARGO_INCREMENTAL: 0,
    RUST_BACKTRACE: "full",
    // build lzma-sys's bundled liblzma from source instead of linking the
    // system one -- the runner's liblzma.so requires a newer glibc than the
    // zigbuild targets allow, and this keeps every build linking it the same way
    LZMA_API_STATIC: 1,
  },
  steps: step(
    lint,
    buildDebug,
    tests,
    crossTests,
    uploadUnsignedWindowsBinaries,
    uploadArtifacts,
    installerTests,
  ),
  outputs: buildJobOutputs,
});

// === sign_windows jobs ===

// Kept separate from the build matrix so compilation and tests finish across
// all targets before SignPath waits on manual release-signing approval, and so
// both Windows architectures submit their binary signing requests in parallel.
function signWithSignPathStep(name: string, artifactId: ExpressionValue, outputDir: string) {
  return step({
    name,
    uses: "signpath/github-action-submit-signing-request@v3",
    with: {
      "api-token": expr("secrets.SIGNPATH_API_TOKEN"),
      "organization-id": expr("secrets.SIGNPATH_ORGANIZATION_ID"),
      "project-slug": "dprint",
      "signing-policy-slug": windowsSigningPolicy,
      "artifact-configuration-slug": "initial",
      "github-artifact-id": artifactId,
      "wait-for-completion": true,
      // production signing requires manual approval in the SignPath UI
      "wait-for-completion-timeout-in-seconds": 10800,
      "output-artifact-directory": outputDir,
      "skip-decompress": true,
    },
  });
}

function verifySignedWindowsExeStep(name: string, sourceDir: string, destinationPath: string) {
  return step({
    name,
    shell: "pwsh",
    env: {
      SIGNPATH_ALLOW_UNTRUSTED_ROOT: isTestWindowsSigning.then("true").else("false"),
    },
    run: [
      `$files = @(Get-ChildItem -Path "${sourceDir}" -Filter "*.exe" -File)`,
      `if ($files.Count -ne 1) { throw "Expected 1 signed exe, found $($files.Count)" }`,
      `$sig = Get-AuthenticodeSignature -FilePath $files[0].FullName`,
      `if ($env:SIGNPATH_ALLOW_UNTRUSTED_ROOT -eq "true") {`,
      `  if ($null -eq $sig.SignerCertificate -or $sig.Status -notin @("Valid", "UnknownError")) {`,
      `    throw "Authenticode verification failed: $($sig.Status) ($($sig.StatusMessage))"`,
      `  }`,
      `} elseif ($sig.Status -ne "Valid") {`,
      `  throw "Authenticode verification failed: $($sig.Status) ($($sig.StatusMessage))"`,
      `}`,
      `Write-Host "Verified signature ($($sig.Status)): $($sig.SignerCertificate.Subject)"`,
      `$destDir = Split-Path -Parent "${destinationPath}"`,
      `New-Item -ItemType Directory -Force -Path $destDir | Out-Null`,
      `Move-Item -Force -Path $files[0].FullName -Destination "${destinationPath}"`,
    ],
  });
}

const windowsX64Profile = profiles.find(profile => profile.target === "x86_64-pc-windows-msvc")!;
const windowsArm64Profile = profiles.find(profile => profile.target === "aarch64-pc-windows-msvc")!;

const uploadUnsignedWindowsInstaller = step({
  name: "Upload unsigned installer for signing (Windows x86_64)",
  id: "upload_unsigned_windows_installer",
  uses: "actions/upload-artifact@v7",
  with: {
    path: `deployment/installer/${windowsX64Profile.installerFileName}`,
    archive: false,
    "retention-days": 1,
    "if-no-files-found": "error",
  },
  outputs: ["artifact-id"] as const,
});

const packageWindowsX64 = step({
  name: `Pre-release (${windowsX64Profile.target})`,
  id: "package",
  if: isRelease,
  run: [
    `(cd target/${windowsX64Profile.target}/release && 7z a -mx9 ${windowsX64Profile.zipFileName} dprint.exe)`,
    `echo "ZIP_CHECKSUM=$(sha256sum target/${windowsX64Profile.target}/release/${windowsX64Profile.zipFileName} | awk '{print $1}')" >> $GITHUB_OUTPUT`,
    `echo "INSTALLER_CHECKSUM=$(sha256sum target/${windowsX64Profile.target}/release/${windowsX64Profile.installerFileName} | awk '{print $1}')" >> $GITHUB_OUTPUT`,
  ],
  outputs: ["ZIP_CHECKSUM", "INSTALLER_CHECKSUM"] as const,
});

const signWindowsX64Job = job("sign_windows_x86_64", {
  name: "sign (x86_64-pc-windows-msvc)",
  runsOn: OperatingSystem.Windows,
  timeoutMinutes: 360,
  needs: [buildJob],
  if: isWindowsSigning,
  defaults: { run: { shell: "bash" } },
  permissions: {
    actions: "read",
    contents: "read",
  },
  steps: [
    step({
      name: "Checkout installer script",
      uses: "actions/checkout@v7",
      with: {
        ref: checkoutRef,
        "persist-credentials": false,
        "sparse-checkout": "deployment/installer/dprint-installer.nsi",
        "sparse-checkout-cone-mode": false,
      },
    }),
    signWithSignPathStep(
      "Sign binary with SignPath (Windows x86_64)",
      buildJob.outputs[windowsX64Profile.unsignedArtifactIdOutputName],
      `${expr("runner.temp")}/signpath-dprint-out`,
    ),
    verifySignedWindowsExeStep(
      "Install and verify signed binary (Windows x86_64)",
      "$env:RUNNER_TEMP/signpath-dprint-out",
      `target/${windowsX64Profile.target}/release/dprint.exe`,
    ),
    step({
      name: "Create installer (Windows x86_64)",
      uses: "joncloud/makensis-action@v2.0",
      with: { "script-file": `${expr("github.workspace")}/deployment/installer/dprint-installer.nsi` },
    }),
    uploadUnsignedWindowsInstaller,
    signWithSignPathStep(
      "Sign installer with SignPath (Windows x86_64)",
      uploadUnsignedWindowsInstaller.outputs["artifact-id"],
      `${expr("runner.temp")}/signpath-installer-out`,
    ),
    verifySignedWindowsExeStep(
      "Install and verify signed installer (Windows x86_64)",
      "$env:RUNNER_TEMP/signpath-installer-out",
      `target/${windowsX64Profile.target}/release/${windowsX64Profile.installerFileName}`,
    ),
    packageWindowsX64,
    step({
      name: `Upload artifacts (${windowsX64Profile.target})`,
      if: isRelease,
      uses: "actions/upload-artifact@v7",
      with: {
        name: windowsX64Profile.artifactsName,
        path: [
          `target/${windowsX64Profile.target}/release/${windowsX64Profile.zipFileName}`,
          `target/${windowsX64Profile.target}/release/${windowsX64Profile.installerFileName}`,
        ].join("\n"),
      },
    }),
  ],
  outputs: {
    ZIP_CHECKSUM: packageWindowsX64.outputs.ZIP_CHECKSUM,
    INSTALLER_CHECKSUM: packageWindowsX64.outputs.INSTALLER_CHECKSUM,
  },
});

const packageWindowsArm64 = step({
  name: `Pre-release (${windowsArm64Profile.target})`,
  id: "package",
  if: isRelease,
  run: [
    `(cd target/${windowsArm64Profile.target}/release && 7z a -mx9 ${windowsArm64Profile.zipFileName} dprint.exe)`,
    `echo "ZIP_CHECKSUM=$(sha256sum target/${windowsArm64Profile.target}/release/${windowsArm64Profile.zipFileName} | awk '{print $1}')" >> $GITHUB_OUTPUT`,
  ],
  outputs: ["ZIP_CHECKSUM"] as const,
});

const signWindowsArm64Job = job("sign_windows_aarch64", {
  name: "sign (aarch64-pc-windows-msvc)",
  runsOn: OperatingSystem.Windows,
  timeoutMinutes: 360,
  needs: [buildJob],
  if: isWindowsSigning,
  defaults: { run: { shell: "bash" } },
  permissions: {
    actions: "read",
    contents: "read",
  },
  steps: [
    signWithSignPathStep(
      "Sign binary with SignPath (Windows aarch64)",
      buildJob.outputs[windowsArm64Profile.unsignedArtifactIdOutputName],
      `${expr("runner.temp")}/signpath-dprint-out`,
    ),
    verifySignedWindowsExeStep(
      "Install and verify signed binary (Windows aarch64)",
      "$env:RUNNER_TEMP/signpath-dprint-out",
      `target/${windowsArm64Profile.target}/release/dprint.exe`,
    ),
    packageWindowsArm64,
    step({
      name: `Upload artifacts (${windowsArm64Profile.target})`,
      if: isRelease,
      uses: "actions/upload-artifact@v7",
      with: {
        name: windowsArm64Profile.artifactsName,
        path: `target/${windowsArm64Profile.target}/release/${windowsArm64Profile.zipFileName}`,
      },
    }),
  ],
  outputs: {
    ZIP_CHECKSUM: packageWindowsArm64.outputs.ZIP_CHECKSUM,
  },
});

function getZipChecksumOutput(profile: typeof profiles[0]): ExpressionValue {
  if (profile.target === windowsX64Profile.target) {
    return signWindowsX64Job.outputs.ZIP_CHECKSUM;
  } else if (profile.target === windowsArm64Profile.target) {
    return signWindowsArm64Job.outputs.ZIP_CHECKSUM;
  } else {
    return buildJob.outputs[profile.zipChecksumEnvVarName];
  }
}

// === test_known_plugins job ===

// Starts up the latest version of every published plugin. This executes third
// party code (process plugins don't run sandboxed), so it runs in its own job
// that never runs for a release and doesn't save any caches. That way nothing
// a plugin does on the runner can make its way into the release artifacts.
// It's slow and rarely affected by a change, so PRs skip it unless they have
// the full CI label.
const testKnownPluginsJob = job("test_known_plugins", {
  name: "test_known_plugins",
  runsOn: "ubuntu-latest",
  timeoutMinutes: 35,
  if: isFullCi.and(isNotRelease).and(isNotTestWindowsSigning),
  permissions: {
    contents: "read",
  },
  env: {
    CARGO_INCREMENTAL: 0,
    RUST_BACKTRACE: "full",
  },
  steps: [
    step({
      name: "Checkout",
      uses: "actions/checkout@v7",
      with: { "persist-credentials": false },
    }),
    step({
      uses: "denoland/setup-deno@v2",
      with: {
        "deno-version": "canary",
      },
    }),
    step({ uses: "dsherret/rust-toolchain-file@v1" }),
    step({
      name: "Build",
      run: "cargo build -p dprint --locked",
    }),
    step({
      name: "Test known plugins",
      run: "./.github/scripts/test_known_plugins.ts target/debug/dprint",
    }),
  ],
});

// === packslip job ===

// Signs a packslip (https://packslip.dev) describing the release zips so
// packslip-compatible installers can pick and verify the right download
// (dprint/dprint#1406). It's a separate job so the action never gets a token
// that can change the release -- the draft_release job attaches the bundle.
// The installer is left out since installers want the dprint executable.
const createPackslip = step({
  name: "Create packslip",
  id: "packslip",
  // an exact version so regenerating never quietly moves the pin to a newer
  // release, since whatever runs here can sign as this workflow
  uses: "jdx/packslip@v1.11.1",
  with: {
    artifacts: profiles.map(profile => `${profile.artifactsName}/${profile.zipFileName}`).join(" "),
    bin: "dprint",
    tag: expr("inputs.version"),
    commit: expr("inputs.ref"),
    // the draft_release job attests the zips (see SHASUMS256.txt)
    attest: "link",
    upload: false,
  },
  outputs: ["bundle"] as const,
});

const packslipJob = job("packslip", {
  name: "packslip",
  runsOn: "ubuntu-latest",
  timeoutMinutes: 15,
  needs: [buildJob, signWindowsX64Job, signWindowsArm64Job],
  if: isRelease,
  permissions: {
    contents: "read",
    // signing with the workflow's identity
    "id-token": "write",
  },
  steps: [
    step({
      name: "Download artifacts",
      uses: "actions/download-artifact@v8",
      with: { pattern: "*-artifacts" },
    }),
    createPackslip,
    step({
      name: "Upload packslip",
      uses: "actions/upload-artifact@v7",
      with: {
        name: "packslip-bundle",
        path: createPackslip.outputs.bundle,
        "if-no-files-found": "error",
      },
    }),
  ],
});

// === draft_release job ===

// Builds the "## Changes" list from the commits between the previous release
// tag and the commit being released. chore/refactor commits and the version bump
// commit itself are noise in release notes, so they're filtered out.
const changelog = step({
  name: "Generate changelog",
  id: "changelog",
  run: [
    `previous_tag="$(git describe --tags --abbrev=0 HEAD^ 2>/dev/null || true)"`,
    `if [ -n "$previous_tag" ]; then`,
    `  echo "Collecting commits since $previous_tag"`,
    `  range="$previous_tag..HEAD"`,
    `else`,
    `  echo "No previous tag found -- using full history"`,
    `  range=HEAD`,
    `fi`,
    `{`,
    `  echo "changelog<<CHANGELOG_EOF"`,
    `  git log --reverse --pretty=format:%s "$range" \\`,
    `    | grep -Ev '^(chore|refactor|ci)(\\([^)]*\\))?!?: ' \\`,
    `    | grep -Ev '^[0-9]+\\.[0-9]+\\.[0-9]+$' \\`,
    `    | sed 's/^/* /'`,
    `  echo ""`,
    `  echo "CHANGELOG_EOF"`,
    `} >> "$GITHUB_OUTPUT"`,
  ],
  outputs: ["changelog"] as const,
});

const draftReleaseJob = job("draft_release", {
  name: "draft_release",
  runsOn: "ubuntu-latest",
  timeoutMinutes: 35,
  needs: [buildJob, signWindowsX64Job, signWindowsArm64Job, packslipJob],
  if: isRelease,
  // contents: drafting the release. id-token + attestations: signing the
  // build provenance attestation. artifact-metadata: creating the artifact
  // storage record, which actions/attest documents as required.
  permissions: {
    contents: "write",
    "id-token": "write",
    attestations: "write",
    "artifact-metadata": "write",
  },
  steps: [
    // must come before the artifact download -- checkout wipes the workspace
    // when it isn't already a git repo. Full history so the changelog step can
    // reach the previous tag.
    step({
      name: "Clone repository",
      uses: "actions/checkout@v7",
      with: { ref: checkoutRef, "fetch-depth": 0, "persist-credentials": false },
    }),
    changelog,
    step({
      name: "Download artifacts",
      uses: "actions/download-artifact@v8",
    }),
    step({
      name: "Output checksums",
      run: profiles.map(profile => {
        const output = [
          `echo "${profile.zipFileName}: ${getZipChecksumOutput(profile)}"`,
        ];
        if (profile.target === "x86_64-pc-windows-msvc") {
          output.push(`echo "${profile.installerFileName}: ${signWindowsX64Job.outputs.INSTALLER_CHECKSUM}"`);
        }
        return output;
      }).flat(),
    }),
    step({
      name: "Create SHASUMS256.txt file",
      run: profiles.map((profile, i) => {
        const op = i === 0 ? ">" : ">>";
        const output = [
          `echo "${getZipChecksumOutput(profile)} ${profile.zipFileName}" ${op} SHASUMS256.txt`,
        ];
        if (profile.target === "x86_64-pc-windows-msvc") {
          output.push(`echo "${signWindowsX64Job.outputs.INSTALLER_CHECKSUM} ${profile.installerFileName}" >> SHASUMS256.txt`);
        }
        return output;
      }).flat(),
    }),
    step({
      name: "Generate artifact attestations",
      uses: "actions/attest-build-provenance@v4",
      with: {
        "subject-checksums": "SHASUMS256.txt",
      },
    }),
    step({
      // a draft left over from an earlier attempt at releasing this version
      // would otherwise stick around next to the new one
      name: "Delete previous draft release",
      env: {
        GH_TOKEN: expr("secrets.GITHUB_TOKEN"),
        VERSION: expr("inputs.version"),
      },
      run: [
        `is_draft="$(gh release view "$VERSION" --repo "$GITHUB_REPOSITORY" --json isDraft --jq .isDraft 2>/dev/null || true)"`,
        `if [ "$is_draft" = "true" ]; then`,
        `  gh release delete "$VERSION" --repo "$GITHUB_REPOSITORY" --yes`,
        `fi`,
      ],
    }),
    step({
      name: "Draft release",
      uses: "softprops/action-gh-release@v2",
      env: {
        GITHUB_TOKEN: expr("secrets.GITHUB_TOKEN"),
      },
      with: {
        // the tag doesn't exist yet. Publishing the draft at the end of the
        // release workflow creates it on this commit.
        tag_name: expr("inputs.version"),
        target_commitish: expr("inputs.ref"),
        files: [
          ...profiles.map(profile => {
            const output = [
              `${profile.artifactsName}/${profile.zipFileName}`,
            ];
            if (profile.target === "x86_64-pc-windows-msvc") {
              output.push(
                `${profile.artifactsName}/${profile.installerFileName}`,
              );
            }
            return output;
          }).flat(),
          "SHASUMS256.txt",
          "packslip-bundle/packslip.sigstore.json",
        ].join("\n"),
        body: `## Changes

${changelog.outputs.changelog}

## Install

Run \`dprint upgrade\` or see https://dprint.dev/install/

## Verification

These artifacts have [build provenance attestations](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations/using-artifact-attestations-to-establish-provenance-for-builds).

Verify a download with the [GitHub CLI](https://cli.github.com/):

\`\`\`shell
gh attestation verify dprint-x86_64-unknown-linux-gnu.zip --repo dprint/dprint
\`\`\`

The zips are also described by a signed [packslip](https://packslip.dev) (\`packslip.sigstore.json\`):

\`\`\`shell
packslip verify packslip.sigstore.json --artifact dprint-x86_64-unknown-linux-gnu.zip
\`\`\`

## Checksums

|Artifact|SHA-256 Checksum|
|:--|:--|
${
  profiles.map(profile => {
    const output: [string, string][] = [
      [profile.zipFileName, `${getZipChecksumOutput(profile)}`],
    ];
    if (profile.target === "x86_64-pc-windows-msvc") {
      output.push(
        [profile.installerFileName, `${signWindowsX64Job.outputs.INSTALLER_CHECKSUM}`],
      );
    }
    return output.map(([name, checksum]) => `|${name}|${checksum}|`);
  }).flat().join("\n")
}
`,
        draft: true,
      },
    }),
  ],
});

// === generate ===

// Changes to only these don't affect the build, so they don't run CI (the
// website workflow checks their formatting). Releases call this workflow
// directly, which doesn't apply path filters, so they always run everything.
const paths = [
  "**",
  "!website/**",
  // tested by the installer tests
  "website/src/assets/install.sh",
  "website/src/assets/install.ps1",
  "!docs/**",
  "!**.md",
];

workflow({
  name: "CI",
  on: {
    workflow_dispatch: {
      inputs: {
        test_windows_signing: {
          description: "Build and sign Windows binaries and installer using SignPath's test-signing policy",
          type: "boolean",
          default: false,
        },
      },
    },
    pull_request: {
      branches: ["main"],
      // labeled so that adding the full CI label starts a run
      types: ["opened", "synchronize", "reopened", "labeled"],
      paths,
    },
    push: { branches: ["main"], paths },
    // called by the release workflow (publish.ts)
    workflow_call: {
      inputs: {
        release: {
          type: "boolean",
          description: "Build the release artifacts and draft the GitHub release",
          default: false,
        },
        ref: { type: "string", description: "Commit to build", default: "" },
        version: { type: "string", description: "Version being released", default: "" },
      },
      secrets: {
        APPLE_CERTIFICATE_BASE64: {
          description: "Base64-encoded Developer ID Application .p12 certificate",
          required: true,
        },
        APPLE_CERTIFICATE_PASSWORD: {
          description: "Password for the Developer ID Application .p12 certificate",
          required: true,
        },
        APPLE_API_KEY_BASE64: {
          description: "Base64-encoded App Store Connect API .p8 private key",
          required: true,
        },
        APPLE_API_KEY_ID: {
          description: "App Store Connect API key ID",
          required: true,
        },
        APPLE_API_ISSUER_ID: {
          description: "App Store Connect API issuer ID",
          required: true,
        },
        SIGNPATH_API_TOKEN: {
          description: "SignPath CI user API token for Windows code signing",
          required: true,
        },
        SIGNPATH_ORGANIZATION_ID: {
          description: "SignPath organization ID for Windows code signing",
          required: true,
        },
      },
    },
  },
  permissions: {},
  concurrency: {
    // the ref is unique per PR (refs/pull/<number>/merge) and per tag, while
    // pushes to main share one so a newer push cancels the run for an older one
    group: "${{ github.workflow }}-${{ github.ref }}",
    cancelInProgress: true,
  },
  jobs: [
    buildJob,
    signWindowsX64Job,
    signWindowsArm64Job,
    testKnownPluginsJob,
    packslipJob,
    draftReleaseJob,
  ],
}).writeOrLint({
  filePath: new URL("./ci.generated.yml", import.meta.url),
  header: "# GENERATED BY ./ci.ts -- DO NOT DIRECTLY EDIT",
});

if (!isLinting) {
  await $`dprint fmt --log-level=warn "**/*.yml"`;
}
