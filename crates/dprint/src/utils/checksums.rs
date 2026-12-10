use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("The checksum did not match the expected checksum.\n\nActual: {actual}\nExpected: {expected}")]
pub struct VerifyChecksumError {
  pub actual: String,
  pub expected: String,
}

pub fn get_sha256_checksum(bytes: &[u8]) -> String {
  use sha2::Digest;
  use sha2::Sha256;
  let mut hasher = Sha256::new();
  hasher.update(bytes);
  format!("{:x}", hasher.finalize())
}

pub fn verify_sha256_checksum(bytes: &[u8], checksum: &str) -> Result<(), VerifyChecksumError> {
  let bytes_checksum = get_sha256_checksum(bytes);
  // the checksum may have been written in uppercase hex
  if !bytes_checksum.eq_ignore_ascii_case(checksum) {
    Err(VerifyChecksumError {
      actual: bytes_checksum,
      expected: checksum.to_string(),
    })
  } else {
    Ok(())
  }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ChecksumPathOrUrl {
  pub path_or_url: String,
  pub checksum: Option<String>,
}

pub fn parse_checksum_path_or_url(text: &str) -> ChecksumPathOrUrl {
  if let Some(index) = text.rfind('@') {
    let path_or_url = text[..index].to_string();
    let checksum = &text[index + 1..];
    // the executable of a process plugin might not have an extension, so then
    // only a sha-256 checksum is split off (ex. not the version in `/a/b@1.0.0/c`)
    let has_extension = |ext: &str| {
      path_or_url
        .len()
        .checked_sub(ext.len())
        .and_then(|start| path_or_url.get(start..))
        .is_some_and(|end| end.eq_ignore_ascii_case(ext))
    };
    if has_extension(".wasm") || has_extension(".json") || has_extension(".exe") || is_sha256_checksum(checksum) {
      return ChecksumPathOrUrl {
        path_or_url,
        checksum: Some(checksum.to_string()),
      };
    }
  }

  ChecksumPathOrUrl {
    path_or_url: text.to_string(),
    checksum: None,
  }
}

fn is_sha256_checksum(text: &str) -> bool {
  text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  pub fn verifies_sha256_checksum_case_insensitively() {
    let checksum = get_sha256_checksum(b"test");
    assert!(verify_sha256_checksum(b"test", &checksum).is_ok());
    assert!(verify_sha256_checksum(b"test", &checksum.to_ascii_uppercase()).is_ok());
    assert_eq!(
      verify_sha256_checksum(b"other", &checksum),
      Err(VerifyChecksumError {
        actual: get_sha256_checksum(b"other"),
        expected: checksum,
      })
    );
  }

  #[test]
  pub fn parses_checksum_path_or_url() {
    assert_eq!(
      parse_checksum_path_or_url("./test/@test/test.wasm"),
      ChecksumPathOrUrl {
        path_or_url: "./test/@test/test.wasm".to_string(),
        checksum: None,
      }
    );
    assert_eq!(
      parse_checksum_path_or_url("./test/test.wasm@ca9a97de84cbb2cd60534eb72c0455f3ca8704743917569ace70499136cf5c9c"),
      ChecksumPathOrUrl {
        path_or_url: "./test/test.wasm".to_string(),
        checksum: Some("ca9a97de84cbb2cd60534eb72c0455f3ca8704743917569ace70499136cf5c9c".to_string()),
      }
    );
    assert_eq!(
      parse_checksum_path_or_url("./test/test.json@ca9a97de84cbb2cd60534eb72c0455f3ca8704743917569ace70499136cf5c9c"),
      ChecksumPathOrUrl {
        path_or_url: "./test/test.json".to_string(),
        checksum: Some("ca9a97de84cbb2cd60534eb72c0455f3ca8704743917569ace70499136cf5c9c".to_string()),
      }
    );
  }

  #[test]
  pub fn parses_checksum_of_executable_path() {
    let checksum = "ca9a97de84cbb2cd60534eb72c0455f3ca8704743917569ace70499136cf5c9c";
    for path in ["/bin/dprint-plugin-exec", "C:\\bin\\dprint-plugin-exec.exe", "./bin/plugin.exe"] {
      assert_eq!(
        parse_checksum_path_or_url(&format!("{}@{}", path, checksum)),
        ChecksumPathOrUrl {
          path_or_url: path.to_string(),
          checksum: Some(checksum.to_string()),
        }
      );
    }
    // the extension is case insensitive
    assert_eq!(
      parse_checksum_path_or_url("./bin/PLUGIN.EXE@abc"),
      ChecksumPathOrUrl {
        path_or_url: "./bin/PLUGIN.EXE".to_string(),
        checksum: Some("abc".to_string()),
      }
    );
    // something else after an @ in a path without an extension isn't a checksum
    assert_eq!(
      parse_checksum_path_or_url("/nix/store/abc-plugin@1.0.0/bin/plugin"),
      ChecksumPathOrUrl {
        path_or_url: "/nix/store/abc-plugin@1.0.0/bin/plugin".to_string(),
        checksum: None,
      }
    );
  }
}
