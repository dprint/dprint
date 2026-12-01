use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use url::Url;

use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::environment::HostRestriction;
use crate::utils::get_running_pids_by_name;
use crate::utils::kill_process_by_id;
use crate::utils::latest_cli_version;
use crate::utils::read_zip_file;

use super::release_verification::RELEASE_BUNDLE_FILE_NAME;
use super::release_verification::verify_release_file;
use super::replace_executable::replace_executable;

// several times larger than what's released
const MAX_BUNDLE_SIZE: usize = 1024 * 1024;
const MAX_ZIP_SIZE: usize = 100 * 1024 * 1024;
const MAX_EXE_SIZE: u64 = 256 * 1024 * 1024;

// Note: To test `dprint upgrade`, you must do so manually at the moment.
// Update ./crates/dprint/Cargo.toml to have a version below the current
// released one, then run `./target/debug/dprint upgrade --log-level=debug`.

pub async fn upgrade<TEnvironment: Environment>(environment: &TEnvironment) -> Result<()> {
  let latest_version = latest_cli_version(environment, HostRestriction::AnyHttps)
    .await
    .context("Error fetching latest CLI version.")?;
  let current_version = environment.cli_version();
  if current_version == latest_version {
    log_stdout_info!(environment, "Already on latest version {}", latest_version);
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

  let exe_bytes = download_executable(environment, &latest_version).await?;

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

/// Downloads the executable of the version, which is verified
/// to be what was released before anything in it is used.
async fn download_executable(environment: &impl Environment, version: &str) -> Result<Vec<u8>> {
  let zip_file_name = release_zip_file_name();
  let bundle = download_release_file(environment, version, RELEASE_BUNDLE_FILE_NAME, MAX_BUNDLE_SIZE).await?;
  let zip_bytes = download_release_file(environment, version, &zip_file_name, MAX_ZIP_SIZE).await?;
  verify_release_file(&bundle, version, &zip_file_name, &zip_bytes).with_context(|| {
    format!(
      concat!(
        "Could not verify that dprint {} is authentic, so it was not installed. The current version ",
        "might be too old to verify it, in which case reinstall dprint: https://dprint.dev/install/"
      ),
      version
    )
  })?;
  read_zip_file(&zip_bytes, if cfg!(windows) { "dprint.exe" } else { "dprint" }, MAX_EXE_SIZE)
}

async fn download_release_file(environment: &impl Environment, version: &str, file_name: &str, max_size: usize) -> Result<Vec<u8>> {
  let url = Url::parse(&format!("https://github.com/dprint/dprint/releases/download/{}/{}", version, file_name))?;
  let options = DownloadOptions {
    host_restriction: HostRestriction::AnyHttps,
    max_size: Some(max_size),
    ..Default::default()
  };
  let (_, file) = environment.download_file_err_404(&url, options).await?;
  Ok(file.content)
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

/// Gets the name of the release zip for the target triple this binary was built for.
fn release_zip_file_name() -> String {
  format!("dprint-{}.zip", env!("TARGET"))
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.0.0" }"#.as_bytes());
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
    environment.set_current_exe_path("/opt/homebrew/bin/dprint");
    environment.add_canonical_path("/opt/homebrew/bin", "/opt/homebrew/Cellar/dprint/0.0.0/bin");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("installed via Homebrew"), "{}", err.to_string());
    environment.clear_logs();
  }

  #[test]
  fn should_not_install_unverified_release() {
    let base_url = "https://github.com/dprint/dprint/releases/download/0.1.0";
    let environment = TestEnvironment::new();
    environment.mk_dir_all(environment.current_exe().unwrap().parent().unwrap()).unwrap();
    environment.write_file(environment.current_exe().unwrap(), "old").unwrap();
    environment
      .set_file_permissions(environment.current_exe().unwrap(), FilePermissions::Test(Default::default()))
      .unwrap();
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
    let zip_url = format!("{}/{}", base_url, super::release_zip_file_name());
    environment.add_remote_file(&zip_url, b"zip");

    // no bundle
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("404"), "{}", err.to_string());

    // the bundle of another release
    let bundle_url = format!("{}/packslip.sigstore.json", base_url);
    environment.add_remote_file(&bundle_url, include_bytes!("testdata/packslip_0.65.0.sigstore.json"));
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(
      err.to_string().contains("Could not verify that dprint 0.1.0 is authentic"),
      "{}",
      err.to_string()
    );

    // redirected to http
    environment.add_remote_file_redirect(&zip_url, "http://example.com/dprint.zip");
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().contains("it is not an https url"), "{}", err.to_string());
    assert_eq!(environment.remote_file_request_count("http://example.com/dprint.zip"), 0);

    assert_eq!(environment.read_file(environment.current_exe().unwrap()).unwrap(), "old");
    environment.clear_logs();
  }

  #[test]
  fn should_upgrade_and_fail_cargo_install() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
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
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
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
  fn should_upgrade_and_fail_different_version_no_remote_zip() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all(environment.current_exe().unwrap().parent().unwrap()).unwrap();
    environment.write_file(environment.current_exe().unwrap(), "").unwrap();
    environment
      .set_file_permissions(environment.current_exe().unwrap(), FilePermissions::Test(Default::default()))
      .unwrap();
    environment.add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#.as_bytes());
    let err = run_test_cli(vec!["upgrade"], &environment).err().unwrap();
    assert!(err.to_string().starts_with("Error downloading"));
    assert_eq!(environment.take_stdout_messages(), vec!["Upgrading from 0.0.0 to 0.1.0..."]);
  }

  #[test]
  fn release_zip_file_name_should_be_a_released_artifact() {
    // only enforced on the CI because a local build may be for a target that isn't released
    if std::env::var_os("CI").is_none() {
      return;
    }
    // the release artifacts are named `dprint-<target>.zip` for each target in ci.ts
    let ci_file = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.ts");
    let ci_text = std::fs::read_to_string(ci_file).unwrap();
    let released_zip_names = ci_text
      .lines()
      .filter_map(|line| line.trim().strip_prefix("target: \"")?.strip_suffix("\","))
      .map(|target| format!("dprint-{}.zip", target))
      .collect::<Vec<_>>();
    assert!(released_zip_names.len() > 10, "failed parsing targets from ci.ts");
    // ex. this would fail if a cargo-zigbuild target like `x86_64-unknown-linux-gnu.2.17` leaked into the name
    let zip_name = super::release_zip_file_name();
    assert!(released_zip_names.contains(&zip_name), "{} is not released: {:?}", zip_name, released_zip_names);
  }
}
