use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use sigstore_verify::SubjectAltName;
use sigstore_verify::VerificationPolicy;
use sigstore_verify::Verifier;
use sigstore_verify::crypto::FulcioCiClaims;
use sigstore_verify::trust_root::SIGSTORE_PRODUCTION_TRUSTED_ROOT;
use sigstore_verify::trust_root::TrustedRoot;
use sigstore_verify::types::Bundle;
use sigstore_verify::types::Sha256Hash;
use sigstore_verify::types::SignatureContent;

use crate::utils::get_sha256_checksum;

/// Name of the file in a release that has the signed description of its zips.
pub const RELEASE_BUNDLE_FILE_NAME: &str = "packslip.sigstore.json";

const ISSUER: &str = "https://token.actions.githubusercontent.com";
/// GitHub's id of the repository, which another repository never has.
const REPOSITORY_ID: &str = "192136193";
const WORKFLOWS_URL: &str = "https://github.com/dprint/dprint/.github/workflows/";
const STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";
const PREDICATE_TYPE: &str = "https://packslip.dev/release/v1";
const PROJECT: &str = "github.com/dprint/dprint";

/// Verifies that the file was released by dprint's repository as the
/// file with the provided name in the provided version.
///
/// The roots of trust are compiled into the executable, so nothing that's
/// downloaded can change what's trusted.
pub fn verify_release_file(bundle: &[u8], version: &str, file_name: &str, file_bytes: &[u8]) -> Result<()> {
  verify_release_checksum(bundle, version, file_name, &get_sha256_checksum(file_bytes))
}

fn verify_release_checksum(bundle: &[u8], version: &str, file_name: &str, checksum: &str) -> Result<()> {
  let bundle = Bundle::from_json(std::str::from_utf8(bundle)?).context("Error parsing the release's signature.")?;
  verify_signature(&bundle, version, checksum).context("Error verifying the release's signature.")?;
  // IMPORTANT: Only look at what's signed after verifying the signature.
  verify_statement(&bundle, version, file_name, checksum)
}

fn verify_signature(bundle: &Bundle, version: &str, checksum: &str) -> Result<()> {
  ring_provider::ensure_installed();
  let trusted_root = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)?;
  // the rest of who signed it is verified by `verify_signer`
  let policy = VerificationPolicy::any_identity().require_issuer(ISSUER);
  let result = Verifier::new(&trusted_root)?.verify(Sha256Hash::from_hex(checksum)?, bundle, &policy)?;
  // the policy requires all these, but ensure an update of the crate never changes that
  if !result.certificate_verified() || !result.sct_verified() || !result.tlog_verified() || !result.identity_policy_checked() {
    bail!("The signature was not completely verified.");
  }
  let (Some(identity), Some(certificate)) = (result.identity(), result.certificate()) else {
    bail!("The signature does not have an identity.");
  };
  verify_signer(identity, &certificate.ci_claims, version)
}

/// Verifies that it was signed by a workflow in dprint's repository which was
/// run by pushing the version's tag.
///
/// Which workflow isn't checked so that it can be renamed. That wouldn't prevent
/// much because whoever pushes a tag chooses what the workflows at that tag do.
fn verify_signer(identity: &SubjectAltName, claims: &FulcioCiClaims, version: &str) -> Result<()> {
  // IMPORTANT: The tag is checked so that the bundle of another release isn't
  // accepted for this version.
  let tag_ref = format!("refs/tags/{}", version);
  // this is the workflow the job is in, so it's not a reusable one of another repository
  let workflow_name = match identity {
    SubjectAltName::Uri(uri) => uri
      .strip_prefix(WORKFLOWS_URL)
      .and_then(|text| text.strip_suffix(&tag_ref))
      .and_then(|text| text.strip_suffix('@')),
    _ => None,
  };
  if !workflow_name.is_some_and(|name| !name.is_empty() && !name.contains(['/', '@'])) {
    bail!("Unexpected identity {:?} for version {}.", identity.as_str(), version);
  }
  let expected_claims = [
    // another repository could call a reusable workflow of this one
    ("repository", &claims.source_repository_identifier, REPOSITORY_ID),
    ("ref", &claims.source_repository_ref, tag_ref.as_str()),
    // IMPORTANT: The workflows that publish packages are able to sign and run the
    // code of dependencies, but aren't run by a push.
    ("trigger", &claims.build_trigger, "push"),
    ("runner", &claims.runner_environment, "github-hosted"),
  ];
  for (name, actual, expected) in expected_claims {
    if actual.as_deref() != Some(expected) {
      bail!(
        "Unexpected {} {:?} in the identity. Expected {:?}.",
        name,
        actual.as_deref().unwrap_or_default(),
        expected
      );
    }
  }
  Ok(())
}

fn verify_statement(bundle: &Bundle, version: &str, file_name: &str, checksum: &str) -> Result<()> {
  let SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
    bail!("The release's signature does not contain a statement.");
  };
  let statement: Statement = serde_json::from_slice(envelope.payload.as_bytes()).context("Error parsing the release's signed statement.")?;
  if statement.statement_type != STATEMENT_TYPE || statement.predicate_type != PREDICATE_TYPE {
    bail!("The release's signed statement is not a packslip.");
  }
  if statement.predicate.project != PROJECT {
    bail!("The release's signed statement is for another project.");
  }
  if statement.predicate.version != version {
    bail!(
      "The release's signed statement is for version {:?}, but expected {}.",
      statement.predicate.version,
      version
    );
  }
  // ensure it's this file rather than any of the release's files (ex. of another target)
  let mut subjects = statement.subject.iter().filter(|subject| subject.name == file_name);
  let (Some(subject), None) = (subjects.next(), subjects.next()) else {
    bail!("Expected the release's signed statement to have {} once.", file_name);
  };
  if subject.digest.sha256 != checksum {
    bail!(
      "The checksum of {} did not match the signed one.\n\nActual: {}\nExpected: {:?}",
      file_name,
      checksum,
      subject.digest.sha256
    );
  }
  Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Statement {
  #[serde(rename = "_type")]
  statement_type: String,
  subject: Vec<Subject>,
  predicate_type: String,
  predicate: Predicate,
}

#[derive(Deserialize)]
struct Subject {
  name: String,
  digest: Digest,
}

#[derive(Deserialize)]
struct Digest {
  sha256: String,
}

#[derive(Deserialize)]
struct Predicate {
  project: String,
  version: String,
}

/// Has sigstore use ring, which is already used for TLS.
mod ring_provider {
  use ring::digest;
  use ring::signature;
  use sigstore_verify::crypto::CryptoProvider;
  use sigstore_verify::crypto::Error;
  use sigstore_verify::crypto::HashContext;
  use sigstore_verify::crypto::Result;
  use sigstore_verify::crypto::SigningScheme;
  use sigstore_verify::crypto::install_default_provider;
  use sigstore_verify::types::HashAlgorithm;

  pub fn ensure_installed() {
    // it's only an error when it's already installed
    _ = install_default_provider(&RingProvider);
  }

  #[derive(Debug)]
  struct RingProvider;

  impl CryptoProvider for RingProvider {
    fn hash(&self, algorithm: HashAlgorithm) -> Result<Box<dyn HashContext>> {
      let algorithm = match algorithm {
        HashAlgorithm::Sha2256 => &digest::SHA256,
        HashAlgorithm::Sha2384 => &digest::SHA384,
        HashAlgorithm::Sha2512 => &digest::SHA512,
        _ => return Err(Error::UnsupportedAlgorithm(format!("cannot compute {algorithm} digests"))),
      };
      Ok(Box::new(RingHashContext(digest::Context::new(algorithm))))
    }

    fn verify_raw(&self, scheme: SigningScheme, public_key: &[u8], data: &[u8], signature: &[u8]) -> Result<()> {
      let algorithm: &'static dyn signature::VerificationAlgorithm = match scheme {
        SigningScheme::EcdsaP256Sha256 => &signature::ECDSA_P256_SHA256_ASN1,
        SigningScheme::EcdsaP256Sha384 => &signature::ECDSA_P256_SHA384_ASN1,
        SigningScheme::EcdsaP384Sha256 => &signature::ECDSA_P384_SHA256_ASN1,
        SigningScheme::EcdsaP384Sha384 => &signature::ECDSA_P384_SHA384_ASN1,
        SigningScheme::Ed25519 => &signature::ED25519,
        SigningScheme::RsaPkcs1Sha256 => &signature::RSA_PKCS1_2048_8192_SHA256,
        SigningScheme::RsaPkcs1Sha384 => &signature::RSA_PKCS1_2048_8192_SHA384,
        SigningScheme::RsaPkcs1Sha512 => &signature::RSA_PKCS1_2048_8192_SHA512,
        // not supported by ring or not used by sigstore's public instance
        _ => return Err(Error::UnsupportedAlgorithm(format!("cannot verify {} signatures", scheme.name()))),
      };
      signature::UnparsedPublicKey::new(algorithm, public_key)
        .verify(data, signature)
        .map_err(|_| Error::Verification(format!("{} signature invalid", scheme.name())))
    }

    fn verify_prehashed(&self, scheme: SigningScheme, _public_key: &[u8], _digest: &[u8], _signature: &[u8]) -> Result<()> {
      // only for signatures directly over a file, which a packslip isn't
      Err(Error::UnsupportedAlgorithm(format!("cannot verify prehashed {} signatures", scheme.name())))
    }
  }

  struct RingHashContext(digest::Context);

  impl HashContext for RingHashContext {
    fn update(&mut self, data: &[u8]) {
      self.0.update(data);
    }

    fn finalize(self: Box<Self>) -> Vec<u8> {
      self.0.finish().as_ref().to_vec()
    }
  }
}

#[cfg(test)]
mod test {
  use base64::Engine;
  use base64::prelude::BASE64_STANDARD;
  use serde_json::Value;

  use super::*;

  // what's in the 0.65.0 release
  const BUNDLE: &str = include_str!("testdata/packslip_0.65.0.sigstore.json");
  const VERSION: &str = "0.65.0";
  const FILE_NAME: &str = "dprint-x86_64-unknown-linux-gnu.zip";
  const CHECKSUM: &str = "d1aaf0c6d015931b860804eda5bf7fac9d29e2253351b7d6b0177e6b03a8776d";
  const OTHER_FILE_NAME: &str = "dprint-aarch64-unknown-linux-gnu.zip";

  #[test]
  fn verifies_release() {
    verify_release_checksum(BUNDLE.as_bytes(), VERSION, FILE_NAME, CHECKSUM).unwrap();
  }

  #[test]
  fn errors_for_other_file_content() {
    let err = verify_release_file(BUNDLE.as_bytes(), VERSION, FILE_NAME, b"other").unwrap_err();
    assert_eq!(
      format!("{:#}", err),
      "Error verifying the release's signature.: artifact mismatch: artifact hash does not match any subject in attestation"
    );
  }

  #[test]
  fn errors_for_other_version() {
    for version in ["0.65.1", "0.64.0", "0.65.0-alpha", "0.65", ""] {
      let err = verify_release_checksum(BUNDLE.as_bytes(), version, FILE_NAME, CHECKSUM).unwrap_err();
      assert!(format!("{:#}", err).contains("identity"), "{:#}", err);
    }
  }

  #[test]
  fn verifies_signer() {
    const IDENTITY: &str = "https://github.com/dprint/dprint/.github/workflows/ci.generated.yml@refs/tags/0.65.0";
    let claims = || {
      let mut claims = FulcioCiClaims::default();
      claims.source_repository_identifier = Some("192136193".to_string());
      claims.source_repository_ref = Some("refs/tags/0.65.0".to_string());
      claims.build_trigger = Some("push".to_string());
      claims.runner_environment = Some("github-hosted".to_string());
      claims
    };
    let verify = |identity: &str| verify_signer(&SubjectAltName::Uri(identity.to_string()), &claims(), VERSION);
    verify(IDENTITY).unwrap();
    // the workflow may be renamed
    verify("https://github.com/dprint/dprint/.github/workflows/release.yml@refs/tags/0.65.0").unwrap();
    for identity in [
      "",
      "https://github.com/dprint/dprint/.github/workflows/@refs/tags/0.65.0",
      "https://github.com/dprint/dprint/.github/workflows/ci.yml",
      "https://github.com/dprint/dprint/.github/workflows/ci.ymlrefs/tags/0.65.0",
      "https://github.com/dprint/dprint/.github/workflows/ci.yml@refs/tags/0.65.1",
      "https://github.com/dprint/dprint/.github/workflows/ci.yml@refs/tags/0.65.0-alpha",
      "https://github.com/dprint/dprint/.github/workflows/ci.yml@refs/heads/0.65.0",
      "https://github.com/dprint/dprint/.github/workflows/ci.yml@refs/heads/a@refs/tags/0.65.0",
      "https://github.com/dprint/dprint/.github/workflows/dir/ci.yml@refs/tags/0.65.0",
      "https://github.com/dprint/other/.github/workflows/ci.yml@refs/tags/0.65.0",
      "https://github.com/other/dprint/.github/workflows/ci.yml@refs/tags/0.65.0",
      "https://example.com/dprint/dprint/.github/workflows/ci.yml@refs/tags/0.65.0",
    ] {
      let err = verify(identity).unwrap_err().to_string();
      assert!(err.starts_with("Unexpected identity"), "{}: {}", identity, err);
    }
    assert!(verify_signer(&SubjectAltName::Email(IDENTITY.to_string()), &claims(), VERSION).is_err());

    let uri = SubjectAltName::Uri(IDENTITY.to_string());
    assert!(verify_signer(&uri, &FulcioCiClaims::default(), VERSION).is_err());
    let tampers: [(&str, fn(&mut FulcioCiClaims, Option<String>)); 4] = [
      ("repository", |claims, value| claims.source_repository_identifier = value),
      ("ref", |claims, value| claims.source_repository_ref = value),
      ("trigger", |claims, value| claims.build_trigger = value),
      ("runner", |claims, value| claims.runner_environment = value),
    ];
    for (name, tamper) in tampers {
      for value in [None, Some("other"), Some("release"), Some("refs/tags/0.65.1"), Some("self-hosted")] {
        let mut claims = claims();
        tamper(&mut claims, value.map(|value| value.to_string()));
        let err = verify_signer(&uri, &claims, VERSION).unwrap_err().to_string();
        assert!(err.starts_with(&format!("Unexpected {} ", name)), "{}", err);
      }
    }
  }

  #[test]
  fn errors_for_other_file_in_release() {
    let err = verify_release_checksum(BUNDLE.as_bytes(), VERSION, OTHER_FILE_NAME, CHECKSUM).unwrap_err();
    assert!(
      err.to_string().starts_with(&format!("The checksum of {} did not match", OTHER_FILE_NAME)),
      "{:#}",
      err
    );
    let err = verify_release_checksum(BUNDLE.as_bytes(), VERSION, "other.zip", CHECKSUM).unwrap_err();
    assert_eq!(err.to_string(), "Expected the release's signed statement to have other.zip once.");
  }

  #[test]
  fn errors_for_tampered_statement() {
    assert_tampered_errors("signed checksum", |bundle| {
      edit_payload(bundle, |text| text.replace(CHECKSUM, &"0".repeat(64)));
    });
    assert_tampered_errors("version", |bundle| {
      edit_payload(bundle, |text| text.replacen("\"version\":\"0.65.0\"", "\"version\":\"0.66.0\"", 1));
    });
  }

  #[test]
  fn errors_for_tampered_verification_material() {
    assert_tampered_errors("signature", |bundle| {
      flip_byte(&mut bundle["dsseEnvelope"]["signatures"][0]["sig"]);
    });
    assert_tampered_errors("certificate", |bundle| {
      flip_byte(&mut bundle["verificationMaterial"]["certificate"]["rawBytes"]);
    });
    assert_tampered_errors("no log entries", |bundle| {
      bundle["verificationMaterial"]["tlogEntries"] = Value::Array(Vec::new());
    });
    assert_tampered_errors("no inclusion proof", |bundle| {
      log_entry(bundle).remove("inclusionProof").unwrap();
    });
    assert_tampered_errors("inclusion proof root", |bundle| {
      flip_byte(&mut log_entry(bundle)["inclusionProof"]["rootHash"]);
    });
    assert_tampered_errors("inclusion promise", |bundle| {
      flip_byte(&mut log_entry(bundle)["inclusionPromise"]["signedEntryTimestamp"]);
    });
    assert_tampered_errors("log entry body", |bundle| {
      flip_byte(&mut log_entry(bundle)["canonicalizedBody"]);
    });
    assert_tampered_errors("integrated time", |bundle| {
      log_entry(bundle)["integratedTime"] = Value::String("1".to_string());
    });
  }

  #[test]
  fn errors_for_invalid_bundle() {
    for text in ["", "{}", "null", "[]"] {
      assert!(verify_release_checksum(text.as_bytes(), VERSION, FILE_NAME, CHECKSUM).is_err());
    }
    assert!(verify_release_checksum(&[0xff], VERSION, FILE_NAME, CHECKSUM).is_err());
  }

  #[test]
  fn verifies_statement() {
    // these aren't reachable with a bundle that's not signed by the release
    // workflow, so check what's done after the signature is verified
    let verify = |from: &str, to: &str| {
      let mut bundle: Value = serde_json::from_str(BUNDLE).unwrap();
      edit_payload(&mut bundle, |text| text.replacen(from, to, 1));
      verify_statement(&Bundle::from_json(&bundle.to_string()).unwrap(), VERSION, FILE_NAME, CHECKSUM)
    };
    let err_text = |from: &str, to: &str| verify(from, to).unwrap_err().to_string();
    verify("", "").unwrap();
    assert_eq!(
      err_text("\"project\":\"github.com/dprint/dprint\"", "\"project\":\"github.com/dprint/other\""),
      "The release's signed statement is for another project."
    );
    assert_eq!(
      err_text("\"version\":\"0.65.0\"", "\"version\":\"0.64.0\""),
      "The release's signed statement is for version \"0.64.0\", but expected 0.65.0."
    );
    assert_eq!(err_text(PREDICATE_TYPE, "other"), "The release's signed statement is not a packslip.");
    assert_eq!(err_text(STATEMENT_TYPE, "other"), "The release's signed statement is not a packslip.");
    // ambiguous
    assert_eq!(
      err_text(OTHER_FILE_NAME, FILE_NAME),
      format!("Expected the release's signed statement to have {} once.", FILE_NAME)
    );
  }

  fn assert_tampered_errors(name: &str, tamper: impl FnOnce(&mut Value)) {
    let mut bundle: Value = serde_json::from_str(BUNDLE).unwrap();
    tamper(&mut bundle);
    assert_ne!(bundle, serde_json::from_str::<Value>(BUNDLE).unwrap(), "{}", name);
    let result = verify_release_checksum(bundle.to_string().as_bytes(), VERSION, FILE_NAME, CHECKSUM);
    assert!(result.is_err(), "{}", name);
  }

  fn log_entry(bundle: &mut Value) -> &mut serde_json::Map<String, Value> {
    bundle["verificationMaterial"]["tlogEntries"][0].as_object_mut().unwrap()
  }

  fn edit_payload(bundle: &mut Value, edit: impl FnOnce(String) -> String) {
    let payload = &mut bundle["dsseEnvelope"]["payload"];
    let text = String::from_utf8(BASE64_STANDARD.decode(payload.as_str().unwrap()).unwrap()).unwrap();
    *payload = Value::String(BASE64_STANDARD.encode(edit(text)));
  }

  fn flip_byte(value: &mut Value) {
    let mut bytes = BASE64_STANDARD.decode(value.as_str().unwrap()).unwrap();
    let index = bytes.len() - 1;
    bytes[index] ^= 1;
    *value = Value::String(BASE64_STANDARD.encode(bytes));
  }
}
