use super::PrintOptions;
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

pub enum Indentation {
  /// Indent with tabs.
  Tabs,
  /// Indent with spaces. Specifies the number of spaces that make up each indentation level.
  Spaces(usize),
}

pub struct WriteItemsPrinter {
  /// Indentation to apply.
  pub indent: Indentation,
  /// Character to use for a newline.
  pub newline: &'static str,
}

impl WriteItemsPrinter {
  pub fn new(indent_width: u8, use_tabs: bool, newline: &'static str) -> Self {
    Self {
      indent: match use_tabs {
        true => Indentation::Tabs,
        false => Indentation::Spaces(indent_width as usize),
      },
      newline,
    }
  }

  pub fn print(&self, items: &[WriteItem]) -> String {
    let mut text = String::with_capacity(self.text_len(items));
    for item in items {
      match *item {
        WriteItem::Indent(n) => match self.indent {
          Indentation::Tabs => push_repeated(&mut text, TABS, n as usize),
          Indentation::Spaces(width) => push_repeated(&mut text, SPACES, width * n as usize),
        },
        WriteItem::Align(columns) => push_repeated(&mut text, SPACES, columns as usize),
        WriteItem::NewLine => text.push_str(self.newline),
        WriteItem::Tab => text.push('\t'),
        WriteItem::Space => text.push(' '),
        WriteItem::String(StringContainer { text: item_text, .. }) => text.push_str(item_text),
      }
    }
    debug_assert_eq!(text.len(), self.text_len(items));
    text
  }

  /// Gets the length in bytes of the text the items print.
  fn text_len(&self, items: &[WriteItem]) -> usize {
    items
      .iter()
      .map(|item| match *item {
        WriteItem::Indent(n) => match self.indent {
          Indentation::Tabs => n as usize,
          Indentation::Spaces(width) => width * n as usize,
        },
        WriteItem::Align(columns) => columns as usize,
        WriteItem::NewLine => self.newline.len(),
        WriteItem::Tab | WriteItem::Space => 1,
        WriteItem::String(StringContainer { text: item_text, .. }) => item_text.len(),
      })
      .sum()
  }
}

impl From<&PrintOptions> for WriteItemsPrinter {
  fn from(value: &PrintOptions) -> Self {
    Self::new(value.indent_width, value.use_tabs, value.new_line_text)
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
