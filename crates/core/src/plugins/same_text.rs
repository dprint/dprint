/// Whether the formatted text is the same as the text, which a plugin checks so it can say the
/// file didn't change.
///
/// It usually is the same, since most files are already formatted (and dprint formats a plugin's
/// output again to check it's stable), so this compares the whole file most of the time. In Wasm,
/// comparing slices calls `memcmp`, which compares a byte at a time there, so this compares 16
/// bytes at a time instead.
pub fn is_same_text(formatted: impl AsRef<[u8]>, text: impl AsRef<[u8]>) -> bool {
  let formatted = formatted.as_ref();
  let text = text.as_ref();
  if cfg!(target_arch = "wasm32") {
    is_same_by_chunks(formatted, text)
  } else {
    formatted == text
  }
}

/// Whether the bytes are the same, comparing them 16 at a time, since arrays of a known size are
/// compared many bytes at a time.
fn is_same_by_chunks(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  let (a_chunks, a_rest) = a.as_chunks::<16>();
  let (b_chunks, b_rest) = b.as_chunks::<16>();
  a_chunks.iter().zip(b_chunks).all(|(a_chunk, b_chunk)| a_chunk == b_chunk) && a_rest == b_rest
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn compares_by_chunks_like_comparing_slices() {
    let text = (0..100u8).collect::<Vec<_>>();
    for len in 0..text.len() {
      let a = &text[..len];
      assert!(is_same_by_chunks(a, a));
      assert!(!is_same_by_chunks(a, &text[..len + 1]));
      // a difference at every position, so it's in a chunk and in the remainder
      for at in 0..len {
        let mut b = a.to_vec();
        b[at] ^= 1;
        assert!(!is_same_by_chunks(a, &b), "{len} {at}");
      }
    }
  }

  #[test]
  fn compares_strings_and_bytes() {
    assert!(is_same_text("a\nb", "a\nb"));
    assert!(!is_same_text("a\nb", "a\nc"));
    assert!(is_same_text(String::from("text"), b"text"));
    assert!(!is_same_text(vec![1u8, 2], [1u8]));
  }
}
