use std::fmt;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: [u8; 2] = [0xFF, 0xFE];
const UTF16_BE_BOM: [u8; 2] = [0xFE, 0xFF];

/// Decodes a file's text from its bytes, which dprint gives a plugin as they are.
///
/// The text is UTF-8, or UTF-8 or UTF-16 that starts with a byte order mark, which isn't part of
/// the returned text. Other bytes are an error, since there's no way to know their encoding, and
/// formatting them as something else could change the file's characters. UTF-8 reuses the bytes'
/// memory.
///
/// Write the formatted text back in the file's encoding with [`FileEncoding::encode`]:
///
/// ```
/// use dprint_core::plugins::decode_file_bytes;
///
/// fn format(file_bytes: Vec<u8>) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
///   let (text, encoding) = decode_file_bytes(file_bytes)?;
///   let formatted = text.trim_end().to_string() + "\n";
///   if formatted == text {
///     return Ok(None);
///   }
///   Ok(Some(encoding.encode(formatted)))
/// }
///
/// // "a " in UTF-16 little endian
/// let bytes = vec![0xFF, 0xFE, b'a', 0, b' ', 0];
/// assert_eq!(format(bytes).unwrap(), Some(vec![0xFF, 0xFE, b'a', 0, b'\n', 0]));
/// ```
pub fn decode_file_bytes(bytes: Vec<u8>) -> Result<(String, FileEncoding), DecodeFileError> {
  if let Some(Utf16Units { units, encoding }) = utf16_units(&bytes)? {
    let mut text = Vec::with_capacity(units.len() + units.len() / 2);
    decode_utf16(units, encoding, &mut text)?;
    // SAFETY: `decode_utf16` only writes UTF-8
    return Ok((unsafe { String::from_utf8_unchecked(text) }, encoding));
  }
  let mut text = String::from_utf8(bytes).map_err(|err| DecodeFileError::InvalidUtf8(err.utf8_error()))?;
  if text.as_bytes().starts_with(&UTF8_BOM) {
    text.drain(..UTF8_BOM.len());
    Ok((text, FileEncoding::Utf8Bom))
  } else {
    Ok((text, FileEncoding::Utf8))
  }
}

/// Decodes a file's text from its bytes like [`decode_file_bytes`], but borrows UTF-8 text from
/// the bytes and decodes UTF-16 text into the arena, so neither allocates on the heap.
#[cfg(feature = "bumpalo")]
pub fn decode_file_bytes_in<'a>(bytes: &'a [u8], bump: &'a bumpalo::Bump) -> Result<(&'a str, FileEncoding), DecodeFileError> {
  if let Some(Utf16Units { units, encoding }) = utf16_units(bytes)? {
    let mut text = bumpalo::collections::Vec::with_capacity_in(units.len() + units.len() / 2, bump);
    decode_utf16(units, encoding, &mut text)?;
    // SAFETY: `decode_utf16` only writes UTF-8
    return Ok((unsafe { std::str::from_utf8_unchecked(text.into_bump_slice()) }, encoding));
  }
  let text = std::str::from_utf8(bytes).map_err(DecodeFileError::InvalidUtf8)?;
  match text.strip_prefix('\u{FEFF}') {
    Some(text) => Ok((text, FileEncoding::Utf8Bom)),
    None => Ok((text, FileEncoding::Utf8)),
  }
}

/// The encoding of a file's text, which [`decode_file_bytes`] finds from its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEncoding {
  /// UTF-8 without a byte order mark.
  Utf8,
  /// UTF-8 that starts with a byte order mark.
  Utf8Bom,
  /// UTF-16 little endian, which starts with a byte order mark.
  Utf16Le,
  /// UTF-16 big endian, which starts with a byte order mark.
  Utf16Be,
}

impl FileEncoding {
  /// Encodes the text as the bytes of a file in this encoding, starting with its byte order mark
  /// if it has one. UTF-8 without a byte order mark reuses the text's memory.
  pub fn encode(self, text: impl Into<String>) -> Vec<u8> {
    let text = text.into();
    match self {
      FileEncoding::Utf8 => text.into_bytes(),
      FileEncoding::Utf8Bom => {
        let mut bytes = Vec::with_capacity(UTF8_BOM.len() + text.len());
        bytes.extend_from_slice(&UTF8_BOM);
        bytes.extend_from_slice(text.as_bytes());
        bytes
      }
      FileEncoding::Utf16Le => encode_utf16::<false>(&text, UTF16_LE_BOM),
      FileEncoding::Utf16Be => encode_utf16::<true>(&text, UTF16_BE_BOM),
    }
  }
}

/// Why [`decode_file_bytes`] couldn't decode a file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeFileError {
  /// The file doesn't start with a UTF-16 byte order mark and isn't UTF-8.
  InvalidUtf8(std::str::Utf8Error),
  /// The file starts with a UTF-16 byte order mark, but its length is an odd number of bytes.
  OddUtf16Length(FileEncoding),
  /// The file starts with a UTF-16 byte order mark, but has a surrogate without its pair.
  UnpairedUtf16Surrogate(FileEncoding, u16),
}

impl fmt::Display for DecodeFileError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      DecodeFileError::InvalidUtf8(err) => write!(f, "The file isn't UTF-8, or UTF-16 that starts with a byte order mark ({err})."),
      DecodeFileError::OddUtf16Length(encoding) => write!(
        f,
        "The file starts with a {} byte order mark, but its length is an odd number of bytes.",
        utf16_name(*encoding)
      ),
      DecodeFileError::UnpairedUtf16Surrogate(encoding, surrogate) => write!(
        f,
        "The file starts with a {} byte order mark, but has an unpaired surrogate ({surrogate:#06X}).",
        utf16_name(*encoding)
      ),
    }
  }
}

impl std::error::Error for DecodeFileError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      DecodeFileError::InvalidUtf8(err) => Some(err),
      DecodeFileError::OddUtf16Length(_) | DecodeFileError::UnpairedUtf16Surrogate(..) => None,
    }
  }
}

struct Utf16Units<'a> {
  units: &'a [[u8; 2]],
  encoding: FileEncoding,
}

/// The UTF-16 code units after the byte order mark, when the bytes start with one.
fn utf16_units(bytes: &[u8]) -> Result<Option<Utf16Units<'_>>, DecodeFileError> {
  let (rest, encoding) = if let Some(rest) = bytes.strip_prefix(&UTF16_LE_BOM) {
    (rest, FileEncoding::Utf16Le)
  } else if let Some(rest) = bytes.strip_prefix(&UTF16_BE_BOM) {
    (rest, FileEncoding::Utf16Be)
  } else {
    return Ok(None);
  };
  let (units, odd) = rest.as_chunks::<2>();
  if odd.is_empty() {
    Ok(Some(Utf16Units { units, encoding }))
  } else {
    Err(DecodeFileError::OddUtf16Length(encoding))
  }
}

/// Somewhere to write UTF-8, so text can be decoded into a `Vec` or an arena.
trait Utf8Buf {
  fn push(&mut self, byte: u8);
  fn extend_from_slice(&mut self, bytes: &[u8]);
}

impl Utf8Buf for Vec<u8> {
  fn push(&mut self, byte: u8) {
    Vec::push(self, byte);
  }
  fn extend_from_slice(&mut self, bytes: &[u8]) {
    Vec::extend_from_slice(self, bytes);
  }
}

#[cfg(feature = "bumpalo")]
impl Utf8Buf for bumpalo::collections::Vec<'_, u8> {
  fn push(&mut self, byte: u8) {
    bumpalo::collections::Vec::push(self, byte);
  }
  fn extend_from_slice(&mut self, bytes: &[u8]) {
    // `extend_from_slice` copies one element at a time
    bumpalo::collections::Vec::extend_from_slice_copy(self, bytes);
  }
}

/// Decodes the UTF-16 code units into UTF-8, writing only valid UTF-8.
fn decode_utf16(units: &[[u8; 2]], encoding: FileEncoding, out: &mut impl Utf8Buf) -> Result<(), DecodeFileError> {
  match encoding {
    FileEncoding::Utf16Be => decode_utf16_units::<true>(units, encoding, out),
    _ => decode_utf16_units::<false>(units, encoding, out),
  }
}

fn decode_utf16_units<const BIG_ENDIAN: bool>(units: &[[u8; 2]], encoding: FileEncoding, out: &mut impl Utf8Buf) -> Result<(), DecodeFileError> {
  let to_unit = |bytes: [u8; 2]| {
    if BIG_ENDIAN { u16::from_be_bytes(bytes) } else { u16::from_le_bytes(bytes) }
  };
  let mut i = 0;
  while i < units.len() {
    // most text is mostly ASCII, so eight units at a time when they're all ASCII
    if let Some(chunk) = units.get(i..i + 8) {
      let chunk: [u16; 8] = std::array::from_fn(|j| to_unit(chunk[j]));
      if chunk.iter().all(|unit| *unit < 0x80) {
        out.extend_from_slice(&chunk.map(|unit| unit as u8));
        i += 8;
        continue;
      }
    }
    // otherwise at least the next eight units one at a time, so a chunk isn't checked again for
    // each of them
    let end = (i + 8).min(units.len());
    while i < end {
      let unit = to_unit(units[i]);
      i += 1;
      if unit < 0x80 {
        out.push(unit as u8);
      } else if unit < 0x800 {
        out.extend_from_slice(&[0xC0 | (unit >> 6) as u8, 0x80 | (unit & 0x3F) as u8]);
      } else if !(0xD800..0xE000).contains(&unit) {
        out.extend_from_slice(&[0xE0 | (unit >> 12) as u8, 0x80 | ((unit >> 6) & 0x3F) as u8, 0x80 | (unit & 0x3F) as u8]);
      } else {
        let low = units.get(i).map(|low| to_unit(*low));
        let Some(low) = low.filter(|low| unit < 0xDC00 && (0xDC00..0xE000).contains(low)) else {
          return Err(DecodeFileError::UnpairedUtf16Surrogate(encoding, unit));
        };
        i += 1;
        let c = 0x10000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
        out.extend_from_slice(&[
          0xF0 | (c >> 18) as u8,
          0x80 | ((c >> 12) & 0x3F) as u8,
          0x80 | ((c >> 6) & 0x3F) as u8,
          0x80 | (c & 0x3F) as u8,
        ]);
      }
    }
  }
  Ok(())
}

fn encode_utf16<const BIG_ENDIAN: bool>(text: &str, bom: [u8; 2]) -> Vec<u8> {
  let to_bytes = |unit: u16| {
    if BIG_ENDIAN { unit.to_be_bytes() } else { unit.to_le_bytes() }
  };
  // a character's UTF-16 is at most twice the bytes of its UTF-8
  let mut bytes = Vec::with_capacity(bom.len() + text.len() * 2);
  bytes.extend_from_slice(&bom);
  let text = text.as_bytes();
  let mut i = 0;
  while i < text.len() {
    // most text is mostly ASCII, so eight bytes at a time when they're all ASCII
    if let Some(chunk) = text.get(i..i + 8) {
      let chunk: &[u8; 8] = chunk.try_into().unwrap();
      if chunk.iter().all(|byte| *byte < 0x80) {
        let units: [[u8; 2]; 8] = std::array::from_fn(|j| to_bytes(u16::from(chunk[j])));
        bytes.extend_from_slice(units.as_flattened());
        i += 8;
        continue;
      }
    }
    // otherwise at least the next eight bytes one character at a time, reading the UTF-8 directly
    // since it's valid
    let end = (i + 8).min(text.len());
    while i < end {
      let byte = text[i];
      let (c, len) = if byte < 0x80 {
        (u32::from(byte), 1)
      } else if byte < 0xE0 {
        ((u32::from(byte & 0x1F) << 6) | u32::from(text[i + 1] & 0x3F), 2)
      } else if byte < 0xF0 {
        let c = (u32::from(byte & 0x0F) << 12) | (u32::from(text[i + 1] & 0x3F) << 6) | u32::from(text[i + 2] & 0x3F);
        (c, 3)
      } else {
        let c = (u32::from(byte & 0x07) << 18) | (u32::from(text[i + 1] & 0x3F) << 12) | (u32::from(text[i + 2] & 0x3F) << 6) | u32::from(text[i + 3] & 0x3F);
        (c, 4)
      };
      i += len;
      if c < 0x10000 {
        bytes.extend_from_slice(&to_bytes(c as u16));
      } else {
        let c = c - 0x10000;
        let ([high0, high1], [low0, low1]) = (to_bytes(0xD800 | (c >> 10) as u16), to_bytes(0xDC00 | (c & 0x3FF) as u16));
        bytes.extend_from_slice(&[high0, high1, low0, low1]);
      }
    }
  }
  bytes
}

fn utf16_name(encoding: FileEncoding) -> &'static str {
  match encoding {
    FileEncoding::Utf16Be => "UTF-16 big endian",
    _ => "UTF-16 little endian",
  }
}

#[cfg(test)]
mod test {
  use super::*;

  // ASCII in runs longer and shorter than a chunk, and characters of each UTF-8 length
  const TEXT: &str = "const a = 'é 中文 😀';\r\nlet b = 1; // ab😀cdefghijklmnop\n\u{7FF}\u{800}\u{FFFF}\u{10000}\u{10FFFF}x";

  fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let bom = if big_endian { UTF16_BE_BOM } else { UTF16_LE_BOM };
    let units = text
      .encode_utf16()
      .flat_map(|unit| if big_endian { unit.to_be_bytes() } else { unit.to_le_bytes() });
    bom.into_iter().chain(units).collect()
  }

  fn cases(text: &str) -> [(FileEncoding, Vec<u8>); 4] {
    [
      (FileEncoding::Utf8, text.into()),
      (FileEncoding::Utf8Bom, [&UTF8_BOM, text.as_bytes()].concat()),
      (FileEncoding::Utf16Le, utf16(text, false)),
      (FileEncoding::Utf16Be, utf16(text, true)),
    ]
  }

  #[test]
  fn decodes_and_encodes_each_encoding() {
    // every length, so each part of the text is at each position in a chunk
    for len in 0..=TEXT.chars().count() {
      let text = TEXT.chars().take(len).collect::<String>();
      for (encoding, bytes) in cases(&text) {
        assert_eq!(decode_file_bytes(bytes.clone()).unwrap(), (text.clone(), encoding), "{encoding:?} {text:?}");
        assert_eq!(encoding.encode(text.clone()), bytes, "{encoding:?} {text:?}");
      }
    }
  }

  #[cfg(feature = "bumpalo")]
  #[test]
  fn decodes_into_an_arena() {
    let bump = bumpalo::Bump::new();
    for (encoding, bytes) in cases(TEXT) {
      assert_eq!(decode_file_bytes_in(&bytes, &bump).unwrap(), (TEXT, encoding), "{encoding:?}");
    }
    // UTF-8 is borrowed
    let bytes = [&UTF8_BOM, TEXT.as_bytes()].concat();
    let (text, _) = decode_file_bytes_in(&bytes, &bump).unwrap();
    assert_eq!(text.as_ptr(), bytes[UTF8_BOM.len()..].as_ptr());
    assert_eq!(
      decode_file_bytes_in(b"caf\xE9", &bump).unwrap_err(),
      decode_file_bytes(b"caf\xE9".to_vec()).unwrap_err()
    );
  }

  #[test]
  fn decodes_utf8_with_a_byte_order_mark_after_the_start_as_text() {
    let text = "a\u{FEFF}";
    assert_eq!(decode_file_bytes(text.into()).unwrap(), (text.to_string(), FileEncoding::Utf8));
  }

  #[test]
  fn decodes_only_a_byte_order_mark() {
    for (encoding, bytes) in cases("") {
      assert_eq!(decode_file_bytes(bytes.clone()).unwrap(), (String::new(), encoding));
      assert_eq!(encoding.encode(""), bytes);
    }
  }

  #[test]
  fn errors_for_text_in_other_encodings() {
    // "café" in Latin-1
    let err = decode_file_bytes(b"caf\xE9".to_vec()).unwrap_err();
    assert!(matches!(err, DecodeFileError::InvalidUtf8(_)));
    assert_eq!(
      err.to_string(),
      "The file isn't UTF-8, or UTF-16 that starts with a byte order mark (incomplete utf-8 byte sequence from index 3)."
    );
    assert!(std::error::Error::source(&err).is_some());
  }

  #[test]
  fn errors_for_invalid_utf16() {
    let err = decode_file_bytes(vec![0xFF, 0xFE, b'a', 0, b'b']).unwrap_err();
    assert_eq!(err, DecodeFileError::OddUtf16Length(FileEncoding::Utf16Le));
    assert_eq!(
      err.to_string(),
      "The file starts with a UTF-16 little endian byte order mark, but its length is an odd number of bytes."
    );

    // the first half of a surrogate pair, then "a"
    let err = decode_file_bytes(vec![0xFE, 0xFF, 0xD8, 0x3D, 0, b'a']).unwrap_err();
    assert_eq!(err, DecodeFileError::UnpairedUtf16Surrogate(FileEncoding::Utf16Be, 0xD83D));
    assert_eq!(
      err.to_string(),
      "The file starts with a UTF-16 big endian byte order mark, but has an unpaired surrogate (0xD83D)."
    );

    // the first half at the end, the second half alone, and the second half first
    // and the second half alone after a chunk of ASCII
    let after_chunk = [0x61; 9].into_iter().chain([0xDE00]).collect::<Vec<u16>>();
    for units in [&[0xD83D][..], &[0xDE00], &[0xDE00, 0xD83D], &after_chunk] {
      let bytes: Vec<u8> = UTF16_LE_BOM.into_iter().chain(units.iter().flat_map(|unit| unit.to_le_bytes())).collect();
      assert!(
        matches!(decode_file_bytes(bytes).unwrap_err(), DecodeFileError::UnpairedUtf16Surrogate(..)),
        "{units:X?}"
      );
    }
  }
}
