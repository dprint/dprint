use std::collections::HashSet;
use std::ffi::OsStr;

use crate::environment::CanonicalizedPathBuf;

use super::GlobPattern;

/// Says whether a file could match the include patterns based on its name.
///
/// It overmatches, but it never rejects a file that the patterns match.
#[derive(Debug)]
pub struct FileNameFilter {
  file_names: HashSet<String>,
  /// What comes after the last dot in the file name.
  extensions: HashSet<String>,
}

impl FileNameFilter {
  /// Returns `None` when the patterns don't limit what the name of a file may
  /// be, or aren't simple enough to know that they do.
  pub fn new(include_patterns: &[GlobPattern], base_dir: &CanonicalizedPathBuf) -> Option<Self> {
    let mut filter = Self {
      file_names: Default::default(),
      extensions: Default::default(),
    };
    for pattern in include_patterns {
      if pattern.is_negated() {
        continue; // only causes less to match
      }
      // a pattern with another base might get changed when building the matcher
      if pattern.base_dir != *base_dir {
        return None;
      }
      filter.add_pattern(&pattern.relative_pattern)?;
    }
    if filter.file_names.is_empty() && filter.extensions.is_empty() {
      return None;
    }
    Some(filter)
  }

  pub fn may_match(&self, file_name: &OsStr) -> bool {
    let Some(file_name) = file_name.to_str() else {
      return true;
    };
    get_extension(file_name).is_some_and(|ext| self.extensions.contains(ext)) || self.file_names.contains(file_name)
  }

  fn add_pattern(&mut self, pattern: &str) -> Option<()> {
    let last_component = pattern.rsplit('/').next()?;
    match last_component.strip_prefix("*.") {
      Some(text) => {
        for text in get_alternatives(text)? {
          // only the last part for something like `*.d.ts`
          self.extensions.insert(get_extension(text).unwrap_or(text).to_string());
        }
      }
      None => {
        for text in get_alternatives(last_component)? {
          self.file_names.insert(text.to_string());
        }
      }
    }
    Some(())
  }
}

/// Gets what the text of `text` or `{text,other}` is, or `None` when it's
/// something more complicated.
fn get_alternatives(text: &str) -> Option<impl Iterator<Item = &str>> {
  let text = text.strip_prefix('{').and_then(|text| text.strip_suffix('}')).unwrap_or(text);
  // the matcher trims whitespace at the end of a pattern
  let is_simple = !text.is_empty() && !text.contains(|c: char| matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\' | '!' | '#') || c.is_whitespace());
  is_simple.then(|| text.split(','))
}

fn get_extension(file_name: &str) -> Option<&str> {
  file_name.rsplit_once('.').map(|(_, ext)| ext)
}

#[cfg(test)]
mod test {
  use super::super::GlobMatcher;
  use super::super::GlobMatcherOptions;
  use super::super::GlobPatterns;
  use super::*;

  #[test]
  fn creates_filter_only_for_simple_patterns() {
    let base_dir = CanonicalizedPathBuf::new_for_testing("/base");
    let has_filter = |patterns: &[&str]| {
      let patterns = GlobPattern::new_vec(patterns.iter().map(|p| p.to_string()).collect(), base_dir.clone());
      FileNameFilter::new(&patterns, &base_dir).is_some()
    };
    assert!(has_filter(&["**/*.ts"]));
    assert!(has_filter(&["**/*.{ts,tsx}", "**/{Cargo.lock,Makefile}"]));
    assert!(has_filter(&["*.ts", "!**/*.d.ts"]));
    assert!(has_filter(&["./src/file.ts"]));
    assert!(!has_filter(&[]));
    assert!(!has_filter(&["!**/*.ts"]));
    assert!(!has_filter(&["**/*.ts", "**/*"]));
    assert!(!has_filter(&["src/**"]));
    assert!(!has_filter(&["src/"]));
    assert!(!has_filter(&["**/*.{ts,{js,jsx}}"]));
    assert!(!has_filter(&["**/*.ts "]));
    // based at another directory
    let patterns = vec![GlobPattern::new("**/*.ts".to_string(), CanonicalizedPathBuf::new_for_testing("/base/sub"))];
    assert!(FileNameFilter::new(&patterns, &base_dir).is_none());
  }

  #[test]
  fn never_rejects_file_that_matches() {
    let patterns = [
      "**/*.ts",
      "*.ts",
      "./*.ts",
      "src/*.ts",
      "**/*.{ts,tsx}",
      "**/*.{d.ts,js}",
      "**/*.d.ts",
      "**/*.",
      "**/*.{ts,}",
      "**/{Makefile,a.b}",
      "**/{,a.b}",
      "Makefile",
      "src/Makefile",
      "**/.ts",
      ".ts",
      "**/*.ts ",
      "**/*.{a/ts,js}",
      "**/{src/a.ts,a.js}",
      "{src/*.ts,**/*.{js,json}}",
      "**/*.[jt]s",
      "**/[a/].ts",
      "**/*.t?",
      "**/*",
      "**",
      "src",
      "src/",
      "src/**",
      "**/\\*.ts",
      "**/a\\.ts",
      "**/#a.ts",
      "#a.ts",
      "!**/*.ts",
      "!a.ts",
    ];
    let names = [
      "a.ts",
      "a.TS",
      "b.tsx",
      "a.d.ts",
      "a.js",
      "a.json",
      "ts",
      ".ts",
      "a.",
      "a",
      "Makefile",
      "makefile",
      "a.b",
      "b",
      "*.ts",
      "#a.ts",
      "a.ts ",
      "src",
      "a.d.ts.bak",
      ".",
      "",
    ];
    let base_dir = CanonicalizedPathBuf::new_for_testing("/base");
    let mut rejected_count = 0;
    for first in patterns {
      for second in patterns {
        for shebangs in [vec![], vec!["#!/bin/sh".to_string()]] {
          let matcher = GlobMatcher::new(
            GlobPatterns {
              arg_includes: None,
              config_includes: Some(GlobPattern::new_vec(vec![first.to_string(), second.to_string()], base_dir.clone())),
              config_includes_from_plugins: false,
              arg_excludes: None,
              config_excludes: Vec::new(),
              shebangs,
            },
            &GlobMatcherOptions {
              case_sensitive: true,
              base_dir: base_dir.clone(),
            },
          );
          let Ok(matcher) = matcher else {
            continue; // invalid pattern
          };
          for dir in ["", "src/", "src/sub/"] {
            for name in names {
              let path = base_dir.join(format!("{dir}{name}"));
              if path.file_name().is_some_and(|name| !matcher.may_match_file_name(name)) {
                rejected_count += 1;
                assert!(!matcher.matches(&path), "patterns: {first:?}, {second:?}, path: {path:?}");
              }
            }
          }
        }
      }
    }
    // ensure this is testing something
    assert!(rejected_count > 1_000, "{rejected_count}");
  }
}
