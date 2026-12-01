use std::io::Read;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha512;
use url::Url;

use super::npm_resolution::NpmRegistryResolution;
use super::npm_resolution::NpmResolutionError;
use super::npm_resolution::fetch_packument_with_options;
use super::npm_resolution::find_version_in_packument;
use super::npm_resolution::get_packument_url;
use super::npm_resolution::get_tarball_url_from_packument;
use super::npm_resolution::latest_version_from_packument;
use super::npm_resolution::resolve_registry_for_package;
use crate::environment::DownloadOptions;
use crate::environment::Environment;
use crate::utils::DependencyAgeCutoff;
use crate::utils::DownloadError;
use crate::utils::Downloader;
use crate::utils::FileDownloader;
use crate::utils::UntrustedDownloadError;
use crate::utils::is_strict_version;

#[derive(Debug, thiserror::Error)]
pub enum NpmExecutableError {
  #[error(transparent)]
  UntrustedDownload(#[from] UntrustedDownloadError),
  #[error(transparent)]
  NpmResolution(#[from] NpmResolutionError),
  #[error(transparent)]
  Download(#[from] DownloadError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(transparent)]
  TryReserve(#[from] std::collections::TryReserveError),
  #[error("Failed to parse npm registry URL")]
  ParseRegistryUrl(#[source] url::ParseError),
  #[error("Failed to parse tarball URL of {display}")]
  ParseTarballUrl {
    display: String,
    #[source]
    err: url::ParseError,
  },
  #[error("Invalid version {version:?}. Expected a full version (ex. 0.65.0).")]
  InvalidRequestedVersion { version: String },
  #[error("Could not find dprint {version} in the registry.")]
  VersionNotInRegistry { version: String },
  #[error("The integrity of the tarball of {display} did not match the registry's.")]
  IntegrityMismatch { display: String },
  #[error("Refusing to install {display} because the registry ({host}) does not say it was published with provenance.")]
  MissingProvenance { display: String, host: String },
  #[error("Refusing to install {display} because it was published from an unexpected repository: {repository:?}")]
  UnexpectedRepository { display: String, repository: String },
  #[error("The registry does not have the sha512 integrity of {display}")]
  MissingIntegrity { display: String },
  #[error("The version of {name} was not a valid version: {version:?}")]
  InvalidPackageVersion { name: String, version: String },
  #[error("{path} in the tarball is larger than the maximum of {max_size} bytes.")]
  TarballFileTooLarge { path: String, max_size: u64 },
  #[error("{path} in the tarball was truncated or is too large.")]
  TarballFileTruncated { path: String },
  #[error("Could not find {path} in the tarball.")]
  TarballFileNotFound { path: String },
}

// several times larger than what's published
const MAX_PACKUMENT_SIZE: usize = 10 * 1024 * 1024;
const MAX_TARBALL_SIZE: usize = 100 * 1024 * 1024;
const MAX_UNPACKED_SIZE: u64 = 256 * 1024 * 1024;

const REPOSITORY_URL: &str = "git+https://github.com/dprint/dprint.git";

/// A version of an npm package that has a dprint executable.
pub struct NpmExecutablePackage {
  name: String,
  version: String,
  registry: NpmRegistryResolution,
  packument: Value,
  packument_url: Url,
}

impl NpmExecutablePackage {
  /// Resolves the latest version, regardless of how old it is.
  ///
  /// IMPORTANT: This only uses the user's own `.npmrc` and never one found from
  /// the current directory, because a project must not be able to choose
  /// where the executable is downloaded from.
  pub async fn resolve_latest(name: &str, downloader: &Downloader<impl Environment>) -> Result<Self, NpmExecutableError> {
    let environment = downloader.environment();
    let registry = resolve_registry_for_package(name, None, environment)?;
    let packument_url = Url::parse(&get_packument_url(&registry.url, name)).map_err(NpmExecutableError::ParseRegistryUrl)?;
    let options = DownloadOptions {
      https_only: true,
      max_size: Some(MAX_PACKUMENT_SIZE),
      ..registry.packument_download_options(&packument_url)
    };
    let packument = fetch_packument_with_options(name, &packument_url, options, downloader).await?;
    let version = latest_version_from_packument(&packument, name)?;
    ensure_valid_version(name, &version)?;
    Ok(Self {
      name: name.to_string(),
      version,
      registry,
      packument,
      packument_url,
    })
  }

  /// Changes to the newest version that's old enough, which
  /// is `None` when there isn't one.
  pub fn into_old_enough(mut self, cutoff: &DependencyAgeCutoff, environment: &impl Environment) -> Result<Option<Self>, NpmExecutableError> {
    self.version = match find_version_in_packument(&self.packument, &self.name, Some(cutoff), environment) {
      Ok(version) => version,
      Err(err) if err.is_minimum_dependency_age() => return Ok(None),
      Err(err) => return Err(err.into()),
    };
    ensure_valid_version(&self.name, &self.version)?;
    Ok(Some(self))
  }

  /// Changes to the version, which errors when it's not in the registry.
  pub fn into_version(mut self, version: &str) -> Result<Self, NpmExecutableError> {
    if !is_strict_version(version) {
      return Err(NpmExecutableError::InvalidRequestedVersion { version: version.to_string() });
    }
    self.version = version.to_string();
    if self.manifest().is_null() {
      return Err(NpmExecutableError::VersionNotInRegistry { version: version.to_string() });
    }
    Ok(self)
  }

  pub fn version(&self) -> &str {
    &self.version
  }

  /// Downloads the package and gets the file at the path in it.
  pub async fn download_file(&self, path: &str, downloader: &Downloader<impl Environment>) -> Result<Vec<u8>, NpmExecutableError> {
    self.ensure_has_provenance()?;
    let integrity = self.integrity()?;
    let tarball_url = Url::parse(&get_tarball_url_from_packument(&self.packument, &self.version, &self.name)?)
      .map_err(|err| NpmExecutableError::ParseTarballUrl { display: self.display(), err })?;
    let options = DownloadOptions {
      https_only: true,
      max_size: Some(MAX_TARBALL_SIZE),
      ..self.registry.tarball_download_options(&self.packument_url, &tarball_url)
    };
    let (_, tarball) = downloader.download_file_err_404(&tarball_url, options).await?;
    if Sha512::digest(&tarball.content).as_slice() != integrity {
      return Err(NpmExecutableError::IntegrityMismatch { display: self.display() });
    }
    read_tarball_file(&tarball.content, path, MAX_UNPACKED_SIZE)
  }

  /// Errors when the registry doesn't say the version was published with
  /// provenance from dprint's repository.
  ///
  /// This trusts the registry. It's for preventing a version that wasn't published
  /// from the CI (ex. with a stolen npm token) rather than a malicious registry.
  fn ensure_has_provenance(&self) -> Result<(), NpmExecutableError> {
    let provenance = self.manifest().pointer("/dist/attestations/provenance");
    // don't check what it says because that changes with the version of the format
    if !provenance.is_some_and(|value| value.is_object()) {
      return Err(NpmExecutableError::MissingProvenance {
        display: self.display(),
        host: self.packument_url.host_str().unwrap_or_default().to_string(),
      });
    }
    // IMPORTANT: Anyone's CI can publish with provenance, but npm only accepts it
    // when it's from the repository in the package.json.
    let repository = self.manifest().pointer("/repository/url").and_then(|value| value.as_str());
    if repository != Some(REPOSITORY_URL) {
      return Err(NpmExecutableError::UnexpectedRepository {
        display: self.display(),
        repository: repository.unwrap_or_default().to_string(),
      });
    }
    Ok(())
  }

  fn integrity(&self) -> Result<Vec<u8>, NpmExecutableError> {
    self
      .manifest()
      .pointer("/dist/integrity")
      .and_then(|v| v.as_str())
      .and_then(|text| text.split_whitespace().find_map(|hash| hash.strip_prefix("sha512-")))
      .and_then(|hash| BASE64_STANDARD.decode(hash).ok())
      .ok_or_else(|| NpmExecutableError::MissingIntegrity { display: self.display() })
  }

  fn manifest(&self) -> &Value {
    // `get` instead of a JSON pointer because the version is a key
    self
      .packument
      .get("versions")
      .and_then(|versions| versions.get(&self.version))
      .unwrap_or(&Value::Null)
  }

  fn display(&self) -> String {
    format!("{}@{}", self.name, self.version)
  }
}

fn ensure_valid_version(name: &str, version: &str) -> Result<(), NpmExecutableError> {
  if !is_strict_version(version) {
    return Err(NpmExecutableError::InvalidPackageVersion {
      name: name.to_string(),
      version: version.to_string(),
    });
  }
  Ok(())
}

/// Reads a single file in the tarball without extracting anything.
fn read_tarball_file(tarball: &[u8], path: &str, max_size: u64) -> Result<Vec<u8>, NpmExecutableError> {
  // limits everything that's decompressed because finding the
  // file decompresses what's before it
  let decoder = flate2::read::GzDecoder::new(tarball).take(max_size);
  let mut archive = tar::Archive::new(decoder);
  for entry in archive.entries()? {
    let mut entry = entry?;
    if entry.header().entry_type().is_file() && entry.path_bytes().as_ref() == path.as_bytes() {
      let size = entry.size();
      if size > max_size {
        return Err(NpmExecutableError::TarballFileTooLarge {
          path: path.to_string(),
          max_size,
        });
      }
      let mut bytes = Vec::new();
      bytes.try_reserve_exact(size as usize)?;
      entry.read_to_end(&mut bytes)?;
      // reading a truncated tarball isn't necessarily an error
      if bytes.len() as u64 != size {
        return Err(NpmExecutableError::TarballFileTruncated { path: path.to_string() });
      }
      return Ok(bytes);
    }
  }
  Err(NpmExecutableError::TarballFileNotFound { path: path.to_string() })
}

#[cfg(test)]
mod test {
  use serde_json::json;

  use crate::environment::TestEnvironment;
  use crate::test_helpers::create_test_npm_tarball;

  use super::*;

  const NAME: &str = "@dprint/test-x64";
  const PACKUMENT_URL: &str = "https://registry.npmjs.org/@dprint/test-x64";
  const TARBALL_URL: &str = "https://registry.npmjs.org/@dprint/test-x64/-/test-x64-1.0.0.tgz";
  const FILE_PATH: &str = "package/dprint";

  #[test]
  fn downloads_file() {
    let environment = TestEnvironment::new();
    assert_eq!(download(&environment, |_| {}).unwrap(), b"exe");
  }

  #[test]
  fn errors_without_provenance() {
    let expected = "Refusing to install @dprint/test-x64@1.0.0 because the registry (registry.npmjs.org) does not say it was published with provenance.";
    let edits: [fn(&mut Value); 4] = [
      |dist| _ = dist.as_object_mut().unwrap().remove("attestations"),
      |dist| dist["attestations"] = json!({}),
      |dist| dist["attestations"]["provenance"] = Value::Null,
      |dist| dist["attestations"]["provenance"] = json!(false),
    ];
    for edit in edits {
      let environment = TestEnvironment::new();
      let err = download(&environment, |manifest| edit(&mut manifest["dist"])).unwrap_err();
      assert_eq!(err.to_string(), expected);
      // nothing is downloaded
      assert_eq!(environment.remote_file_request_count(TARBALL_URL), 0);
    }
  }

  #[test]
  fn errors_for_other_repository() {
    for repository in [
      json!({ "url": "git+https://github.com/other/dprint.git" }),
      json!({ "url": "git+https://github.com/dprint/dprint.git.example.com" }),
      json!({}),
      json!("dprint/dprint"),
      Value::Null,
    ] {
      let environment = TestEnvironment::new();
      let err = download(&environment, |manifest| manifest["repository"] = repository.clone()).unwrap_err();
      assert!(err.to_string().contains("published from an unexpected repository"), "{}", err);
      // nothing is downloaded
      assert_eq!(environment.remote_file_request_count(TARBALL_URL), 0);
    }
  }

  #[test]
  fn errors_for_integrity() {
    let other = format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(b"other")));
    for (value, expected) in [
      (json!(other), "did not match"),
      (json!("sha512-"), "did not match"),
      (json!("sha512-?"), "does not have the sha512 integrity"),
      (json!("sha1-AAAA"), "does not have the sha512 integrity"),
      (Value::Null, "does not have the sha512 integrity"),
    ] {
      let environment = TestEnvironment::new();
      let err = download(&environment, |manifest| manifest["dist"]["integrity"] = value.clone()).unwrap_err();
      assert!(err.to_string().contains(expected), "{}", err);
    }
  }

  #[test]
  fn errors_for_http() {
    let environment = TestEnvironment::new();
    let err = download(&environment, |manifest| manifest["dist"]["tarball"] = json!("http://example.com/a.tgz")).unwrap_err();
    assert!(err.to_string().contains("not an https url"), "{}", err);
    let environment = TestEnvironment::new();
    environment.add_remote_file_redirect(TARBALL_URL, "http://example.com/a.tgz");
    let err = download(&environment, |_| {}).unwrap_err();
    assert!(err.to_string().contains("not an https url"), "{}", err);
    assert_eq!(environment.remote_file_request_count("http://example.com/a.tgz"), 0);
  }

  #[test]
  fn only_uses_npmrc_of_user() {
    // the project's is ignored
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/project").unwrap();
    environment.write_file("/project/.npmrc", "registry=https://project.example/").unwrap();
    environment.set_cwd("/project");
    download(&environment, |_| {}).unwrap();

    let environment = TestEnvironment::new();
    let home_dir = environment.get_home_dir().unwrap();
    environment.mk_dir_all(&home_dir).unwrap();
    environment.write_file(home_dir.join(".npmrc"), "registry=https://user.example/").unwrap();
    download(&environment, |_| {}).unwrap_err();
    assert_eq!(environment.remote_file_request_count("https://user.example/@dprint/test-x64"), 1);
    assert_eq!(environment.remote_file_request_count(PACKUMENT_URL), 0);
  }

  #[test]
  fn errors_for_invalid_version() {
    let environment = TestEnvironment::new();
    environment.add_remote_file_bytes(PACKUMENT_URL, json!({ "dist-tags": { "latest": "../1.0.0" } }).to_string().into_bytes());
    let err = resolve_and_download(&environment).unwrap_err();
    assert_eq!(err.to_string(), "The version of @dprint/test-x64 was not a valid version: \"../1.0.0\"");
  }

  #[test]
  fn reads_tarball_file() {
    let tarball = create_test_npm_tarball(&[("package/other", &[b'a'; 4096]), (FILE_PATH, &[b'b'; 1000])]);
    assert_eq!(read_tarball_file(&tarball, FILE_PATH, 100_000).unwrap(), vec![b'b'; 1000]);
    assert!(read_tarball_file(&tarball, "package/missing", 100_000).is_err());
    assert!(read_tarball_file(&tarball, FILE_PATH, 999).is_err());
    // what's before it is too large
    assert!(read_tarball_file(&tarball, FILE_PATH, 3000).is_err());
    // its content is past the limit
    assert!(read_tarball_file(&tarball, FILE_PATH, 512 + 4096 + 512 + 500).is_err());
    assert!(read_tarball_file(b"invalid", FILE_PATH, 100_000).is_err());
  }

  fn download(environment: &TestEnvironment, edit: impl FnOnce(&mut Value)) -> Result<Vec<u8>, NpmExecutableError> {
    let tarball = create_test_npm_tarball(&[("package/package.json", b"{}"), (FILE_PATH, b"exe")]);
    let mut manifest = json!({
      "repository": { "type": "git", "url": REPOSITORY_URL },
      "dist": {
        "tarball": TARBALL_URL,
        "integrity": format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(&tarball))),
        "attestations": { "provenance": { "predicateType": "https://slsa.dev/provenance/v1" } },
      },
    });
    edit(&mut manifest);
    let packument = json!({ "dist-tags": { "latest": "1.0.0" }, "versions": { "1.0.0": manifest } });
    environment.add_remote_file_bytes(PACKUMENT_URL, packument.to_string().into_bytes());
    environment.add_remote_file_bytes(TARBALL_URL, tarball);
    resolve_and_download(environment)
  }

  fn resolve_and_download(environment: &TestEnvironment) -> Result<Vec<u8>, NpmExecutableError> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
      let package = NpmExecutablePackage::resolve_latest(NAME, &Downloader::for_testing(environment)).await?;
      package.download_file(FILE_PATH, &Downloader::for_testing(environment)).await
    })
  }
}
