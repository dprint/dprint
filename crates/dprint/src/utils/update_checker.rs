use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use dprint_core::plugins::error_to_string;
use serde_json::Value;
use thiserror::Error;
use url::Url;

#[derive(Debug, Error)]
enum UpdateCheckError {
  #[error(transparent)]
  UrlParse(#[from] url::ParseError),
  #[error(transparent)]
  Download(#[from] DownloadError),
  #[error(transparent)]
  Json(#[from] serde_json::Error),
  #[error("Root was not object.")]
  RootNotObject,
  #[error("Could not find version.")]
  MissingVersion,
  #[error("version was not a string.")]
  VersionNotString,
  #[error("version was not a valid version: {0:?}")]
  InvalidVersion(String),
}

const MAX_VERSION_FILE_SIZE: usize = 64 * 1024;

pub async fn is_out_of_date(downloader: &Downloader<impl Environment>) -> Option<String> {
  let environment = downloader.environment();
  log_debug!(environment, "Checking if CLI out of date...");
  match latest_cli_version(downloader).await {
    Ok(latest_version) => {
      let current_version = environment.cli_version();
      if current_version == latest_version {
        log_debug!(environment, "CLI version matched.");
        None
      } else {
        log_debug!(environment, "Current version: {}\nLatest version: {}", current_version, latest_version);
        Some(latest_version)
      }
    }
    Err(err) => {
      log_debug!(environment, "Error fetching CLI version: {}", error_to_string(&err));
      None
    }
  }
}

/// Gets the latest version, which is always a valid version and
/// so is safe to display.
async fn latest_cli_version(downloader: &Downloader<impl Environment>) -> Result<String, UpdateCheckError> {
  let options = DownloadOptions {
    max_size: Some(MAX_VERSION_FILE_SIZE),
    ..Default::default()
  };
  let (_, file) = downloader
    .download_file_err_404(&Url::parse("https://plugins.dprint.dev/cli.json")?, options)
    .await?;
  let data: Value = serde_json::from_slice(&file.content)?;
  let obj = data.as_object().ok_or(UpdateCheckError::RootNotObject)?;
  let version = obj.get("version").ok_or(UpdateCheckError::MissingVersion)?;
  let version = version.as_str().ok_or(UpdateCheckError::VersionNotString)?;
  if !is_strict_version(version) {
    return Err(UpdateCheckError::InvalidVersion(version.to_string()));
  }
  Ok(version.to_string())
}

/// Whether the text is exactly how a version is written (ex. no leading `v`).
pub fn is_strict_version(text: &str) -> bool {
  // don't rely only on the parser for which characters there may be
  text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    && deno_semver::Version::parse_standard(text).is_ok_and(|version| version.to_string() == text)
}

#[cfg(test)]
mod test {
  use crate::environment::TestEnvironmentBuilder;

  use super::*;

  #[test]
  fn gets_latest_cli_version_valid() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.1.0" }"#)
      .build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(latest_cli_version(&Downloader::for_testing(&environment)).await.unwrap(), "0.1.0");
    });
  }

  #[test]
  fn validates_version() {
    for version in ["0.0.0", "0.65.0", "10.20.30", "1.0.0-alpha.1", "1.0.0+build"] {
      assert!(is_strict_version(version), "{}", version);
    }
    for version in [
      "",
      "latest",
      "1",
      "1.0",
      "v1.0.0",
      "01.0.0",
      " 1.0.0",
      "1.0.0\n",
      "1.0.0/..",
      "1.0.0?",
      "1.0.0#",
      "1.0.0\\",
      "1.0.0-\u{1b}[2J",
      "..",
      "../../../../evil/repo/releases/download/1.0.0",
      "%2e%2e/%2e%2e/%2e%2e/%2e%2e/evil/repo/releases/download/1.0.0",
      "1.0.0-%2e%2e",
    ] {
      assert!(!is_strict_version(version), "{:?}", version);
    }
  }

  #[test]
  fn errors_for_invalid_or_large_version_file() {
    let get_error = |text: String| {
      let environment = TestEnvironmentBuilder::new().build();
      environment.add_remote_file_bytes("https://plugins.dprint.dev/cli.json", text.into_bytes());
      let error = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
      let result = error.clone();
      environment.clone().run_in_runtime(async move {
        *result.borrow_mut() = latest_cli_version(&Downloader::for_testing(&environment)).await.unwrap_err().to_string();
      });
      error.take()
    };
    assert_eq!(
      get_error(r#"{ "version": "../1.0.0" }"#.to_string()),
      "version was not a valid version: \"../1.0.0\""
    );
    assert!(get_error(" ".repeat(MAX_VERSION_FILE_SIZE + 1)).contains("larger than the maximum"));
  }

  #[test]
  fn gets_latest_cli_version_if_out_of_date() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "2.2.1" }"#)
      .build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(is_out_of_date(&Downloader::for_testing(&environment)).await, Some("2.2.1".to_string()));
    });
  }

  #[test]
  fn gets_if_not_out_of_date() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file("https://plugins.dprint.dev/cli.json", r#"{ "version": "0.0.0" }"#)
      .build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(is_out_of_date(&Downloader::for_testing(&environment)).await, None);
    });
  }

  #[test]
  fn is_out_of_date_invalid() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file("https://plugins.dprint.dev/cli.json", r#"{}"#)
      .build();
    environment.clone().run_in_runtime(async move {
      assert_eq!(is_out_of_date(&Downloader::for_testing(&environment)).await, None);
    });
  }

  #[test]
  fn is_out_of_date_err() {
    let environment = TestEnvironmentBuilder::new().build();
    environment.add_remote_file_error("https://plugins.dprint.dev/cli.json", r#"err"#);
    environment.clone().run_in_runtime(async move {
      assert_eq!(is_out_of_date(&Downloader::for_testing(&environment)).await, None);
    });
  }
}
