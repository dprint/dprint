use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use deno_semver::Version;

use crate::arg_parser::UpgradeSubCommand;
use crate::environment::Environment;
use crate::plugins::NpmExecutablePackage;
use crate::plugins::resolve_dependency_age_cutoff;
use crate::utils::get_running_pids_by_name;
use crate::utils::kill_process_by_id;

use super::replace_executable::replace_executable;

// Note: To test `dprint upgrade`, you must do so manually at the moment.
// Update ./crates/dprint/Cargo.toml to have a version below the current
// released one, then run `./target/debug/dprint upgrade --log-level=debug`.

pub async fn upgrade<TEnvironment: Environment>(cmd: &UpgradeSubCommand, environment: &TEnvironment) -> Result<()> {
  if environment.env_var("DPRINT_IGNORE_CERTS").is_some_and(|value| !value.is_empty()) {
    bail!("Cannot upgrade when DPRINT_IGNORE_CERTS is set because what's downloaded could be from anyone. Unset it and try again.");
  }

  let package_name = npm_package_name(env!("TARGET")).with_context(|| format!("dprint is not released for {}.", env!("TARGET")))?;
  let age_cutoff = resolve_dependency_age_cutoff(cmd.minimum_dependency_age.as_ref(), None, environment);
  let package = NpmExecutablePackage::resolve_latest(package_name, age_cutoff.as_ref(), environment)
    .await
    .context("Error fetching latest CLI version.")?;
  let latest_version = package.version();
  let current_version = environment.cli_version();
  if current_version == latest_version {
    log_stdout_info!(environment, "Already on latest version {}", latest_version);
    return Ok(());
  }
  if !is_newer_version(latest_version, &current_version)? {
    log_stdout_info!(
      environment,
      "Not upgrading because the current version {} is newer than {}",
      current_version,
      latest_version
    );
    return Ok(());
  }

  log_stdout_info!(environment, "Upgrading from {} to {}...", current_version, latest_version);

  let exe_path = environment.current_exe()?;
  ensure_not_managed(&exe_path)?;
  // this is the file that gets replaced rather than a symlink to it (ex. what
  // Homebrew has in its bin directory)
  let exe_path = environment.canonicalize(&exe_path)?.into_path_buf();
  ensure_not_managed(&exe_path)?;

  let permissions = environment.file_permissions(&exe_path)?;

  if permissions.readonly() {
    bail!("You do not have write permission to {}", exe_path.display());
  }

  let exe_path_in_package = if cfg!(windows) { "package/dprint.exe" } else { "package/dprint" };
  let exe_bytes = package.download_file(exe_path_in_package, environment).await?;

  if !environment.is_real() {
    // kind of hard to test this with a test environment
    panic!("Need real environment.");
  }

  replace_executable(environment, &exe_path, &exe_bytes, permissions, |new_exe_path| {
    validate_executable(new_exe_path)?;
    // now that it's known to work, as they might be using the current executable
    try_kill_other_dprint_processes(environment);
    Ok(())
  })
  .context("Upgrade error")?;

  log_stdout_info!(environment, "Upgraded to dprint {}", latest_version);

  Ok(())
}

/// Errors when the executable should be upgraded by what installed it.
fn ensure_not_managed(exe_path: &Path) -> Result<()> {
  let mut components = exe_path.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).peekable();
  while let Some(component) = components.next() {
    let next_component = components.peek().map(|c| c.as_str());
    if component == "node_modules" {
      bail!("Cannot upgrade with `dprint upgrade` when the dprint executable is within a node_modules folder. Upgrade with npm instead.");
    } else if component == ".cargo" {
      bail!("It looks like you might have installed dprint with cargo install. Upgrade with cargo instead.");
    } else if component == "deno" && next_component == Some("npm") {
      bail!("It looks like you might have installed dprint with Deno. Upgrade by running the following instead: deno install -A -f npm:dprint");
    } else if component == "cellar" && next_component == Some("dprint") {
      // the directory this is in depends on the platform (ex. /usr/local,
      // /opt/homebrew, /home/linuxbrew/.linuxbrew) and can be changed
      bail!("Cannot upgrade with `dprint upgrade` when the dprint executable is installed via Homebrew. Run `brew upgrade dprint` instead.");
    }
  }
  Ok(())
}

fn validate_executable(path: &Path) -> Result<()> {
  let status = Command::new(path).stderr(Stdio::null()).stdout(Stdio::null()).arg("-v").status()?;
  if !status.success() {
    bail!("Status was not success.");
  }
  Ok(())
}

fn try_kill_other_dprint_processes(environment: &impl Environment) {
  let pids = match get_running_pids_by_name("dprint") {
    Ok(pids) => pids,
    Err(err) => {
      log_debug!(environment, "Error getting dprint processes. {:#}", err);
      return;
    }
  };
  let current_pid = std::process::id();
  for pid in pids {
    // it's important to not kill the current process obviously
    if pid != current_pid {
      log_debug!(environment, "Killing process with pid {}...", pid);
      if let Err(err) = kill_process_by_id(pid) {
        log_debug!(environment, "Error killing process with pid {}: {:#}", pid, err);
      }
    }
  }
}

fn is_newer_version(version: &str, current_version: &str) -> Result<bool> {
  Ok(Version::parse_standard(version)? > Version::parse_standard(current_version)?)
}

/// Gets the npm package that has the executable for the target triple (see deployment/npm/build.ts).
fn npm_package_name(target: &str) -> Option<&'static str> {
  Some(match target {
    "x86_64-pc-windows-msvc" => "@dprint/win32-x64",
    "aarch64-pc-windows-msvc" => "@dprint/win32-arm64",
    "x86_64-apple-darwin" => "@dprint/darwin-x64",
    "aarch64-apple-darwin" => "@dprint/darwin-arm64",
    "x86_64-unknown-linux-gnu" => "@dprint/linux-x64-glibc",
    "x86_64-unknown-linux-musl" => "@dprint/linux-x64-musl",
    "aarch64-unknown-linux-gnu" => "@dprint/linux-arm64-glibc",
    "aarch64-unknown-linux-musl" => "@dprint/linux-arm64-musl",
    "riscv64gc-unknown-linux-gnu" => "@dprint/linux-riscv64-glibc",
    "riscv64gc-unknown-linux-musl" => "@dprint/linux-riscv64-musl",
    "loongarch64-unknown-linux-gnu" => "@dprint/linux-loong64-glibc",
    "loongarch64-unknown-linux-musl" => "@dprint/linux-loong64-musl",
    "powerpc64le-unknown-linux-gnu" => "@dprint/linux-ppc64-glibc",
    "powerpc64le-unknown-linux-musl" => "@dprint/linux-ppc64-musl",
    "s390x-unknown-linux-gnu" => "@dprint/linux-s390x-glibc",
    "aarch64-linux-android" => "@dprint/android-arm64",
    "x86_64-linux-android" => "@dprint/android-x64",
    "x86_64-unknown-freebsd" => "@dprint/freebsd-x64",
    "aarch64-unknown-freebsd" => "@dprint/freebsd-arm64",
    _ => return None,
  })
}

#[cfg(test)]
mod test {
  use crate::environment::Environment;
  use crate::environment::FilePermissions;
  use crate::environment::TestEnvironment;
  use crate::environment::TestFilePermissions;
  use crate::test_helpers::run_test_cli;

  #[test]
  fn should_not_upgrade_same_version() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.0.0");
    run_test_cli(vec!["upgrade"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Already on latest version 0.0.0"]);
  }

  #[test]
  fn should_upgrade_and_fail_readonly() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all(environment.current_exe().unwrap().parent().unwrap()).unwrap();
    environment.write_file(environment.current_exe().unwrap(), "").unwrap();
    environment
      .set_file_permissions(
        environment.current_exe().unwrap(),
        FilePermissions::Test(TestFilePermissions { readonly: true }),
      )
      .unwrap();
    add_npm_version(&environment, "0.1.0");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      format!("You do not have write permission to {}", environment.current_exe().unwrap().display())
    );
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn should_upgrade_and_fail_node_modules() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_current_exe_path("/test/node_modules/dprint/dprint");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "Cannot upgrade with `dprint upgrade` when the dprint executable is within a node_modules folder. Upgrade with npm instead.",
    );
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn should_upgrade_and_fail_homebrew() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_current_exe_path("/usr/local/Cellar/dprint");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "Cannot upgrade with `dprint upgrade` when the dprint executable is installed via Homebrew. Run `brew upgrade dprint` instead.",
    );
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn should_detect_homebrew_prefixes() {
    for prefix in ["/usr/local", "/opt/homebrew", "/home/linuxbrew/.linuxbrew", "/custom"] {
      let path = format!("{}/Cellar/dprint/0.1.0/bin/dprint", prefix);
      assert!(super::ensure_not_managed(path.as_ref()).is_err(), "{}", path);
    }
    super::ensure_not_managed("/home/david/.dprint/bin/dprint".as_ref()).unwrap();
    super::ensure_not_managed("/home/cellar/bin/dprint".as_ref()).unwrap();
  }

  #[test]
  fn should_upgrade_and_fail_homebrew_symlink() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_current_exe_path("/opt/homebrew/bin/dprint");
    environment.add_canonical_path("/opt/homebrew/bin", "/opt/homebrew/Cellar/dprint/0.0.0/bin");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("installed via Homebrew"), "{}", err.to_string());
    environment.clear_logs();
  }

  #[test]
  fn should_not_downgrade() {
    assert!(super::is_newer_version("0.10.0", "0.9.0").unwrap());
    assert!(super::is_newer_version("1.0.0", "1.0.0-alpha").unwrap());
    assert!(!super::is_newer_version("0.9.0", "0.10.0").unwrap());
    assert!(!super::is_newer_version("1.0.0-alpha", "1.0.0").unwrap());

    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.0.0-alpha");
    run_test_cli(vec!["upgrade"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["Not upgrading because the current version 0.0.0 is newer than 0.0.0-alpha"]
    );
  }

  #[test]
  fn should_not_upgrade_when_ignoring_certs() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_env_var("DPRINT_IGNORE_CERTS", Some("1"));
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("DPRINT_IGNORE_CERTS is set"), "{}", err.to_string());
    assert_eq!(environment.remote_file_request_count(&packument_url()), 0);
  }

  #[test]
  fn should_use_minimum_dependency_age() {
    let environment = TestEnvironment::new();
    let packument = r#"{ "dist-tags": { "latest": "0.1.0" }, "versions": { "0.1.0": {} }, "time": { "0.1.0": "2100-01-01T00:00:00.000Z" } }"#;
    environment.add_remote_file(&packument_url(), packument.as_bytes());
    let home_dir = environment.get_home_dir().unwrap();
    environment.mk_dir_all(&home_dir).unwrap();
    environment.write_file(home_dir.join(".npmrc"), "min-release-age=3").unwrap();
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("old enough"), "{}", err.to_string());
    // ignores it
    environment.set_current_exe_path("/usr/local/Cellar/dprint");
    let err = run_test_cli(vec!["upgrade", "--minimum-dependency-age=0"], &environment).err().unwrap();
    assert!(err.to_string().contains("Homebrew"), "{}", err.to_string());
    environment.clear_logs();
  }

  #[test]
  fn should_not_install_without_integrity() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all(environment.current_exe().unwrap().parent().unwrap()).unwrap();
    environment.write_file(environment.current_exe().unwrap(), "old").unwrap();
    environment
      .set_file_permissions(environment.current_exe().unwrap(), FilePermissions::Test(Default::default()))
      .unwrap();
    add_npm_version(&environment, "0.1.0");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("does not have the sha512 integrity"), "{}", err.to_string());
    assert_eq!(environment.read_file(environment.current_exe().unwrap()).unwrap(), "old");
    environment.clear_logs();
  }

  #[test]
  fn should_upgrade_and_fail_cargo_install() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_current_exe_path("/home/david/.cargo/dprint");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "It looks like you might have installed dprint with cargo install. Upgrade with cargo instead.",
    );
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn should_upgrade_and_fail_deno_install() {
    let environment = TestEnvironment::new();
    add_npm_version(&environment, "0.1.0");
    environment.set_current_exe_path("/usr/local/deno/npm/registry.npmjs.org/dprint/0.34.0/dprint");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      concat!(
        "It looks like you might have installed dprint with Deno. ",
        "Upgrade by running the following instead: deno install -A -f npm:dprint",
      ),
    );
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn should_know_npm_package_of_released_targets() {
    let root_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    // these files aren't in the published crate
    let Ok(ci_text) = std::fs::read_to_string(root_dir.join(".github/workflows/ci.ts")) else {
      return;
    };
    let build_text = std::fs::read_to_string(root_dir.join("deployment/npm/build.ts")).unwrap();
    let targets = ci_text
      .lines()
      .filter_map(|line| line.trim().strip_prefix("target: \"")?.strip_suffix("\","))
      .collect::<Vec<_>>();
    assert!(targets.len() > 10, "failed parsing targets from ci.ts");
    for target in targets {
      // the fields of the package follow its zip file name
      let zip_file_name = format!("zipFileName: \"dprint-{}.zip\"", target);
      let (_, text) = build_text.split_once(&zip_file_name).unwrap_or_else(|| panic!("{} is not in build.ts", target));
      let (text, _) = text.split_once('}').unwrap();
      let parts = ["os", "cpu", "libc"]
        .into_iter()
        .filter_map(|field| Some(text.split_once(&format!("{}: \"", field))?.1.split_once('"')?.0))
        .collect::<Vec<_>>();
      assert_eq!(super::npm_package_name(target), Some(format!("@dprint/{}", parts.join("-")).as_str()));
    }
    assert_eq!(super::npm_package_name("other"), None);
  }

  fn add_npm_version(environment: &TestEnvironment, version: &str) {
    let packument = serde_json::json!({ "dist-tags": { "latest": version }, "versions": { version: {} } });
    environment.add_remote_file_bytes(&packument_url(), packument.to_string().into_bytes());
  }

  fn packument_url() -> String {
    format!("https://registry.npmjs.org/{}", super::npm_package_name(env!("TARGET")).unwrap())
  }
}
