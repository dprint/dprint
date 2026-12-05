use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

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

/// Formats a file's bytes, which dprint gives a plugin as they are, with a function that formats
/// its text, then encodes the formatted text back in the file's encoding.
///
/// `format` gets the text from [`decode_file_bytes`], so without a byte order mark, and when
/// formatting a range, the range of the text from [`FileEncoding::text_range`]. It returns the
/// formatted text, or `None` when the text didn't change.
///
/// The text is owned, so a formatter that needs a `String` gets it with [`Cow::into_owned`]
/// without copying, except when it's borrowed to remove a UTF-8 byte order mark from a file
/// that's already formatted.
///
/// Formatting the whole file removes a UTF-8 byte order mark, even when the text is already
/// formatted. Formatting a range keeps it, since only the range changes. UTF-16 always keeps its
/// byte order mark, since the file couldn't be decoded as UTF-16 again without it. A plugin that
/// keeps a UTF-8 byte order mark can use [`decode_file_bytes`] and [`FileEncoding::encode`]
/// instead.
///
/// ```
/// use dprint_core::plugins::format_file_bytes_as_text;
/// use dprint_core::plugins::DecodeFileError;
///
/// fn format(file_bytes: Vec<u8>) -> Result<Option<Vec<u8>>, DecodeFileError> {
///   format_file_bytes_as_text(file_bytes, None, |text, _range| {
///     let formatted = text.trim_end().to_string() + "\n";
///     Ok(if formatted == text { None } else { Some(formatted) })
///   })
/// }
///
/// // UTF-8 with a byte order mark loses it, even when the text is already formatted
/// assert_eq!(format(b"\xEF\xBB\xBFa\n".to_vec()).unwrap(), Some(b"a\n".to_vec()));
/// // "a " in UTF-16 little endian keeps its byte order mark
/// let bytes = vec![0xFF, 0xFE, b'a', 0, b' ', 0];
/// assert_eq!(format(bytes).unwrap(), Some(vec![0xFF, 0xFE, b'a', 0, b'\n', 0]));
/// ```
pub fn format_file_bytes_as_text<E: From<DecodeFileError>>(
  bytes: Vec<u8>,
  range: Option<Range<usize>>,
  format: impl FnOnce(Cow<'_, str>, Option<Range<usize>>) -> Result<Option<String>, E>,
) -> Result<Option<Vec<u8>>, E> {
  let (text, encoding) = decode_file_bytes(bytes)?;
  let range = range.map(|range| encoding.text_range(&text, range));
  if range.is_none() && encoding == FileEncoding::Utf8Bom {
    // the text is borrowed so it's kept for removing the mark from a file that's already formatted
    let formatted = format(Cow::Borrowed(&text), None)?;
    return Ok(Some(FileEncoding::Utf8.encode(formatted.unwrap_or(text))));
  }
  let formatted = format(Cow::Owned(text), range)?;
  Ok(formatted.map(|text| encoding.encode(text)))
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

  /// The encoding without a UTF-8 byte order mark, for a plugin that removes it (ex. since a
  /// format says not to write one). UTF-16 keeps its byte order mark, since the file couldn't be
  /// decoded as UTF-16 again without it.
  ///
  /// ```
  /// use dprint_core::plugins::FileEncoding;
  ///
  /// assert_eq!(FileEncoding::Utf8Bom.without_utf8_bom(), FileEncoding::Utf8);
  /// assert_eq!(FileEncoding::Utf16Le.without_utf8_bom(), FileEncoding::Utf16Le);
  /// ```
  pub fn without_utf8_bom(self) -> FileEncoding {
    match self {
      FileEncoding::Utf8Bom => FileEncoding::Utf8,
      encoding => encoding,
    }
  }

  /// The range of the decoded text for a range of the file's bytes, which is what dprint gives a
  /// plugin to format, so a plugin can format the same part of the text.
  ///
  /// `text` is the text [`decode_file_bytes`] decoded from the file. An end that's inside a
  /// character (ex. between the bytes of a UTF-16 code unit, or the two code units of a surrogate
  /// pair) moves to the start or end of the character, so the range only ever grows to include
  /// it, and an end past the text is the end of the text. UTF-8 without a byte order mark is the
  /// same range.
  ///
  /// ```
  /// use dprint_core::plugins::decode_file_bytes;
  ///
  /// // "é😀a" in UTF-16 little endian: the byte order mark, then 1, 2 and 1 code units
  /// let bytes = vec![0xFF, 0xFE, 0xE9, 0, 0x3D, 0xD8, 0x00, 0xDE, b'a', 0];
  /// let (text, encoding) = decode_file_bytes(bytes).unwrap();
  /// // the bytes of "😀" are 4..8 in the file and 2..6 in the text
  /// assert_eq!(encoding.text_range(&text, 4..8), 2..6);
  /// assert_eq!(&text[2..6], "😀");
  /// ```
  pub fn text_range(self, text: &str, file_range: Range<usize>) -> Range<usize> {
    match self {
      FileEncoding::Utf8 => file_range,
      FileEncoding::Utf8Bom => {
        let start = file_range.start.saturating_sub(UTF8_BOM.len()).min(text.len());
        let end = file_range.end.saturating_sub(UTF8_BOM.len()).min(text.len());
        floor_char_boundary(text, start)..ceil_char_boundary(text, end.max(start))
      }
      FileEncoding::Utf16Le | FileEncoding::Utf16Be => {
        // the offsets in code units after the byte order mark, rounding the start down and the
        // end up when they're between the bytes of a code unit
        let start = file_range.start.saturating_sub(UTF16_LE_BOM.len()) / 2;
        let end = file_range.end.saturating_sub(UTF16_LE_BOM.len()).div_ceil(2).max(start);
        let (text_start, start_units) = utf16_offset_to_text_offset(text, (0, 0), start, false);
        // continue from the start, since the end is after it
        let (text_end, _) = utf16_offset_to_text_offset(text, (text_start, start_units), end, true);
        text_start..text_end
      }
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

/// The offset in the text of the UTF-16 code unit at `target`, scanning from `from` (a text offset
/// and the code units before it). When `target` is inside a surrogate pair, it's the start of the
/// character, or its end when `round_up`. Returns the text offset and the code units before it.
fn utf16_offset_to_text_offset(text: &str, from: (usize, usize), target: usize, round_up: bool) -> (usize, usize) {
  let bytes = text.as_bytes();
  let (mut i, mut units) = from;
  while i < bytes.len() && units < target {
    // ASCII is a code unit a byte, so eight at a time when they're all ASCII and before the target
    if units + 8 <= target
      && let Some(chunk) = bytes.get(i..i + 8)
      && chunk.iter().all(|byte| *byte < 0x80)
    {
      i += 8;
      units += 8;
      continue;
    }
    // characters of four UTF-8 bytes are two code units, and the rest are one
    let (len, char_units) = match bytes[i] {
      0..0x80 => (1, 1),
      0x80..0xE0 => (2, 1),
      0xE0..0xF0 => (3, 1),
      _ => (4, 2),
    };
    if units + char_units > target {
      // the target is between the code units of a surrogate pair
      return if round_up { (i + len, units + char_units) } else { (i, units) };
    }
    i += len;
    units += char_units;
  }
  (i, units)
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
  while !text.is_char_boundary(index) {
    index -= 1;
  }
  index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
  while !text.is_char_boundary(index) {
    index += 1;
  }
  index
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
  fn maps_utf16_ranges_to_the_text() {
    // ASCII runs longer than a chunk, and characters of one, two, three and four UTF-8 bytes
    let text = "abcdefghij é中😀x😀 klmnopqrstuv";
    for big_endian in [false, true] {
      let bytes = utf16(text, big_endian);
      let (decoded, encoding) = decode_file_bytes(bytes.clone()).unwrap();
      assert_eq!(decoded, text);
      // each character's range of bytes in the file and in the text
      let mut spans = Vec::new();
      let mut file_offset = 2;
      for (text_offset, c) in text.char_indices() {
        let file_end = file_offset + c.len_utf16() * 2;
        spans.push((file_offset..file_end, text_offset..text_offset + c.len_utf8()));
        file_offset = file_end;
      }
      let expected_start = |start: usize| {
        (spans.iter())
          .find(|(file, _)| file.start <= start && start < file.end)
          .map_or(if start <= 2 { 0 } else { text.len() }, |(_, text)| text.start)
      };
      let expected_end = |end: usize| {
        (spans.iter())
          .find(|(file, _)| file.start < end && end <= file.end)
          .map_or(if end <= 2 { 0 } else { text.len() }, |(_, text)| text.end)
      };
      for start in 0..=bytes.len() + 2 {
        for end in start..=bytes.len() + 2 {
          let range = encoding.text_range(text, start..end);
          let expected = expected_start(start)..expected_end(end).max(expected_start(start));
          assert_eq!(range, expected, "{start}..{end} {big_endian}");
          // it's always a range of the text that can be sliced
          assert!(text.get(range).is_some());
        }
      }
    }
  }

  #[test]
  fn maps_utf8_ranges_to_the_text() {
    let text = "aé中😀b";
    for start in 0..=text.len() + 5 {
      for end in start..=text.len() + 5 {
        assert_eq!(FileEncoding::Utf8.text_range(text, start..end), start..end);
        let range = FileEncoding::Utf8Bom.text_range(text, start..end);
        // the byte order mark's three bytes come off, and a range inside a character grows to it
        let bom_start = start.saturating_sub(3).min(text.len());
        assert!(range.start <= bom_start && text.is_char_boundary(range.start), "{start}..{end}");
        assert!(range.end >= end.saturating_sub(3).min(text.len()).max(bom_start), "{start}..{end}");
        assert!(text.get(range.clone()).is_some(), "{start}..{end}");
        assert!(range.start + 4 > bom_start && range.end < end.saturating_sub(3).min(text.len()).max(bom_start) + 4);
      }
    }
    assert_eq!(FileEncoding::Utf8Bom.text_range(text, 3..4), 0..1);
    assert_eq!(FileEncoding::Utf8Bom.text_range(text, 4..5), 1..3);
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

  #[test]
  fn formats_utf8() {
    assert_eq!(format_spaces("a  =  'é'".into(), None), Ok(Some("a = 'é'".into())));
    assert_eq!(format_spaces("a = 1".into(), None), Ok(None));
  }

  #[test]
  fn formats_utf8_and_removes_byte_order_mark() {
    let bytes = [&UTF8_BOM, "a  =  'é'".as_bytes()].concat();
    assert_eq!(format_spaces(bytes, None), Ok(Some("a = 'é'".into())));
  }

  #[test]
  fn removes_byte_order_mark_from_formatted_utf8() {
    let bytes = [&UTF8_BOM, "a = 1".as_bytes()].concat();
    assert_eq!(format_spaces(bytes, None), Ok(Some("a = 1".into())));
  }

  #[test]
  fn keeps_utf8_byte_order_mark_when_formatting_range() {
    // the range is of the file's bytes, which start with the mark's three bytes
    let bytes = [&UTF8_BOM, "a  =  1\nb  =  2".as_bytes()].concat();
    let b_start = bytes.iter().position(|byte| *byte == b'b').unwrap();
    let expected = [&UTF8_BOM, "a  =  1\nb = 2".as_bytes()].concat();
    assert_eq!(format_spaces(bytes.clone(), Some(b_start..bytes.len())), Ok(Some(expected.clone())));
    // a range that's already formatted isn't a change
    assert_eq!(format_spaces(expected.clone(), Some(b_start..expected.len())), Ok(None));
  }

  #[test]
  fn formats_utf16_and_keeps_byte_order_mark() {
    for big_endian in [false, true] {
      let result = format_spaces(utf16("a  =  'é😀'", big_endian), None);
      assert_eq!(result, Ok(Some(utf16("a = 'é😀'", big_endian))), "{big_endian}");
      assert_eq!(format_spaces(utf16("a = 1", big_endian), None), Ok(None), "{big_endian}");
    }
  }

  #[test]
  fn formats_utf16_range() {
    let bytes = utf16("a  =  1\nb  =  2", false);
    // "b" is the ninth code unit, after the two bytes of the byte order mark
    let b_start = 2 + 8 * 2;
    let result = format_spaces(bytes.clone(), Some(b_start..bytes.len()));
    assert_eq!(result, Ok(Some(utf16("a  =  1\nb = 2", false))));
  }

  #[test]
  fn errors_formatting_other_encodings() {
    // "é" in Latin-1
    let err = format_spaces(b"a = '\xE9'".to_vec(), None).unwrap_err();
    assert!(matches!(err, TestError::Decode(DecodeFileError::InvalidUtf8(_))), "{err:?}");
  }

  #[test]
  fn gives_owned_text_unless_removing_utf8_byte_order_mark() {
    let is_owned = |bytes: Vec<u8>, range: Option<Range<usize>>| {
      let mut is_owned = None;
      format_file_bytes_as_text::<DecodeFileError>(bytes, range, |text, _| {
        is_owned = Some(matches!(text, Cow::Owned(_)));
        Ok(None)
      })
      .unwrap();
      is_owned.unwrap()
    };
    for (encoding, bytes) in cases("a") {
      assert_eq!(is_owned(bytes.clone(), None), encoding != FileEncoding::Utf8Bom, "{encoding:?}");
      assert!(is_owned(bytes.clone(), Some(0..bytes.len())), "{encoding:?}");
    }
  }

  #[test]
  fn returns_format_error() {
    let result = format_file_bytes_as_text(b"a".to_vec(), None, |_, _| Err(TestError::Format));
    assert_eq!(result, Err(TestError::Format));
  }

  #[derive(Debug, PartialEq)]
  enum TestError {
    Decode(DecodeFileError),
    Format,
  }

  impl From<DecodeFileError> for TestError {
    fn from(err: DecodeFileError) -> Self {
      TestError::Decode(err)
    }
  }

  /// Formats with a formatter that collapses runs of spaces in the range, or in all the text.
  fn format_spaces(bytes: Vec<u8>, range: Option<Range<usize>>) -> Result<Option<Vec<u8>>, TestError> {
    format_file_bytes_as_text(bytes, range, |text, range| {
      assert!(!text.starts_with('\u{FEFF}'), "the formatter shouldn't get the byte order mark");
      let range = range.unwrap_or(0..text.len());
      let mut formatted = text[range.clone()].to_string();
      while formatted.contains("  ") {
        formatted = formatted.replace("  ", " ");
      }
      let formatted = format!("{}{}{}", &text[..range.start], formatted, &text[range.end..]);
      Ok(if formatted == text { None } else { Some(formatted) })
    })
  }
}
