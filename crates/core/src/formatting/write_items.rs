use super::StringContainer;

#[derive(Clone, Copy)]
pub enum WriteItem<'a> {
  String(&'a StringContainer<'a>),
  Indent(u8),
  /// Columns of spaces after the indentation.
  Align(u32),
  NewLine,
  Tab,
  Space,
}

impl WriteItem<'_> {
  /// Pushes the text of the item.
  #[inline]
  pub fn push_text(&self, text: &mut String, indent_width: u8, use_tabs: bool, new_line_text: &str) {
    match *self {
      WriteItem::Indent(n) => {
        if use_tabs {
          push_repeated(text, TABS, n as usize)
        } else {
          push_repeated(text, SPACES, indent_width as usize * n as usize)
        }
      }
      WriteItem::Align(columns) => push_repeated(text, SPACES, columns as usize),
      WriteItem::NewLine => text.push_str(new_line_text),
      WriteItem::Tab => text.push('\t'),
      WriteItem::Space => text.push(' '),
      WriteItem::String(StringContainer { text: item_text, .. }) => text.push_str(item_text),
    }
  }
}

const SPACES: &str = "                                                                ";
const TABS: &str = "\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t";

/// Pushes `count` characters of a string made of one repeated single byte character.
fn push_repeated(text: &mut String, chars: &'static str, mut count: usize) {
  while count > chars.len() {
    text.push_str(chars);
    count -= chars.len();
  }
  text.push_str(&chars[..count]);
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn push_repeated_handles_counts_over_chunk_size() {
    for count in [0, 1, 15, 16, 17, 63, 64, 65, 128, 130] {
      let mut text = String::new();
      push_repeated(&mut text, SPACES, count);
      assert_eq!(text, " ".repeat(count));
      let mut text = String::new();
      push_repeated(&mut text, TABS, count);
      assert_eq!(text, "\t".repeat(count));
    }
  }
}
