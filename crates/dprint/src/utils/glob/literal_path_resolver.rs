use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use sys_traits::FsDirEntry;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;
use sys_traits::FsReadDir;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::utils::fs::listed_file_size;

/// The amount of paths that need to be in a directory for it to be listed.
const MIN_PATHS_TO_LIST_DIR: usize = 8;

/// Limits listing a directory to this many entries for each of the paths in
/// it, which stops a few paths in a huge directory from being slower.
const MAX_ENTRIES_PER_PATH: usize = 4;

/// A longer path might be canonicalized differently on Windows.
const MAX_LISTED_PATH_LEN: usize = 200;

/// Looks up what the paths provided on the command line are.
///
/// Statting and canonicalizing is most of the time spent on a path, so when
/// many of the paths are in the same directory (ex. `--staged` or an expanded
/// shell glob) the directory is canonicalized and listed once instead. The
/// names in a listing are the actual ones, so a path with a name that's in
/// there doesn't have a casing difference to resolve, and it's not a symlink
/// because only regular files are used from the listing.
pub struct LiteralPathResolver<'a, TEnvironment: Environment> {
  environment: &'a TEnvironment,
  /// The amount of paths in each directory.
  path_counts: HashMap<&'a Path, usize>,
  listed_dirs: HashMap<&'a Path, Option<ListedDir>>,
}

struct ListedDir {
  path: CanonicalizedPathBuf,
  /// The files by name along with their sizes when listing provided them.
  files: HashMap<OsString, Option<u64>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedLiteralPath {
  /// The canonicalized path.
  pub path: PathBuf,
  pub is_file: bool,
  /// The size in bytes when finding out what's at the path provided it.
  pub size: Option<u64>,
}

impl<'a, TEnvironment: Environment> LiteralPathResolver<'a, TEnvironment> {
  pub fn new(environment: &'a TEnvironment, paths: impl Iterator<Item = &'a Path>) -> Self {
    let mut path_counts = HashMap::new();
    for dir in paths.filter_map(|path| path.parent()) {
      *path_counts.entry(dir).or_default() += 1;
    }
    Self {
      environment,
      path_counts,
      listed_dirs: Default::default(),
    }
  }

  /// Gets what's at the path, or `None` when nothing exists there.
  pub fn resolve(&mut self, path: &'a Path) -> Option<ResolvedLiteralPath> {
    match self.resolve_from_listed_dir(path) {
      Some(resolved) => Some(resolved),
      None => resolve_path(self.environment, path),
    }
  }

  fn resolve_from_listed_dir(&mut self, path: &'a Path) -> Option<ResolvedLiteralPath> {
    let file_name = path.file_name()?;
    let dir = path.parent()?;
    let path_count = *self.path_counts.get(dir)?;
    if path_count < MIN_PATHS_TO_LIST_DIR {
      return None;
    }
    let environment = self.environment;
    let listed_dir = self.listed_dirs.entry(dir).or_insert_with(|| {
      Some(ListedDir {
        files: read_files(environment, dir, path_count.saturating_mul(MAX_ENTRIES_PER_PATH))?,
        path: environment.canonicalize(dir).ok()?,
      })
    });
    let listed_dir = listed_dir.as_ref()?;
    let size = *listed_dir.files.get(file_name)?;
    let path = listed_dir.path.join(file_name);
    if path.as_os_str().len() > MAX_LISTED_PATH_LEN {
      return None;
    }
    Some(ResolvedLiteralPath { path, is_file: true, size })
  }
}

/// Gets the regular files in the directory, or `None` when the directory can't
/// be read or has more entries than the maximum.
fn read_files(environment: &impl Environment, dir: &Path, max_entries: usize) -> Option<HashMap<OsString, Option<u64>>> {
  let mut files = HashMap::new();
  for (i, entry) in environment.fs_read_dir(dir).ok()?.enumerate() {
    if i >= max_entries {
      return None;
    }
    let entry = entry.ok()?;
    if entry.file_type().ok()?.is_file() {
      files.insert(entry.file_name().into_owned(), listed_file_size(&entry));
    }
  }
  Some(files)
}

fn resolve_path(environment: &impl Environment, path: &Path) -> Option<ResolvedLiteralPath> {
  let mut metadata = environment.fs_symlink_metadata(path).ok()?;
  // resolve symlinks and casing differences so the path gets classified
  // and matched based on where it actually is on the file system
  let path = match environment.canonicalize(path) {
    Ok(canonical) => canonical.into_path_buf(),
    Err(_) => path.to_path_buf(),
  };
  if metadata.file_type().is_symlink() {
    // stat the canonicalized path to see what the symlink points at
    metadata = environment.fs_symlink_metadata(&path).ok()?;
    if metadata.file_type().is_symlink() {
      return None; // a broken symlink stays a glob like a nonexistent path
    }
  }
  Some(ResolvedLiteralPath {
    path,
    is_file: !metadata.file_type().is_dir(),
    size: Some(metadata.len()),
  })
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::RealEnvironment;
  use crate::environment::RealEnvironmentOptions;
  use crate::environment::TestEnvironmentBuilder;
  use crate::utils::LogLevel;

  #[test]
  fn same_as_looking_up_each_path() {
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      ..Default::default()
    })
    .unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    let dir = temp_dir.path().join("dir");
    environment.mk_dir_all(dir.join("sub.txt")).unwrap();
    let mut names = Vec::new();
    for i in 0..MIN_PATHS_TO_LIST_DIR {
      let name = format!("file{i}.txt");
      environment.write_file(dir.join(&name), "").unwrap();
      names.push(name);
    }
    environment.write_file(dir.join("[id].txt"), "").unwrap();
    // a directory, something that doesn't exist, and casing differences
    names.extend(["[id].txt", "sub.txt", "missing.txt", "FILE0.txt", "file1.TXT", "SUB.txt"].map(|name| name.to_string()));
    #[cfg(unix)]
    {
      use std::os::unix::fs::symlink;
      symlink(dir.join("file0.txt"), dir.join("link.txt")).unwrap();
      symlink(dir.join("sub.txt"), dir.join("dir_link")).unwrap();
      symlink(dir.join("nothing"), dir.join("broken_link")).unwrap();
      symlink(&dir, temp_dir.path().join("linked_dir")).unwrap();
      names.extend(["link.txt", "dir_link", "broken_link"].map(|name| name.to_string()));
    }

    for dir in [dir, temp_dir.path().join("DIR"), temp_dir.path().join("linked_dir")] {
      let paths = names.iter().map(|name| dir.join(name)).collect::<Vec<_>>();
      let mut resolver = LiteralPathResolver::new(&environment, paths.iter().map(|path| path.as_path()));
      for path in &paths {
        let mut expected = resolve_path(&environment, path);
        let mut actual = resolver.resolve(path);
        // the size isn't always provided when listing a directory
        if let (Some(actual), Some(expected)) = (&mut actual, &mut expected) {
          if cfg!(windows) && actual.is_file {
            assert_eq!(actual.size, expected.size, "{}", path.display());
          }
          actual.size = None;
          expected.size = None;
        }
        assert_eq!(actual, expected, "{}", path.display());
      }
    }
  }

  #[test]
  fn lists_dir_when_many_paths_in_it() {
    let get_stat_count = |path_count: usize, other_count: usize| {
      let mut builder = TestEnvironmentBuilder::new();
      for i in 0..path_count {
        builder.write_file(format!("/dir/{i}.txt"), "");
      }
      for i in 0..other_count {
        builder.write_file(format!("/dir/other{i}.txt"), "");
      }
      let environment = builder.build();
      let paths = (0..path_count).map(|i| PathBuf::from(format!("/dir/{i}.txt"))).collect::<Vec<_>>();
      let mut resolver = LiteralPathResolver::new(&environment, paths.iter().map(|path| path.as_path()));
      let start_count = environment.path_kind_count();
      for path in &paths {
        let resolved = resolver.resolve(path).unwrap();
        assert_eq!((&resolved.path, resolved.is_file), (path, true));
      }
      environment.path_kind_count() - start_count
    };
    let min = MIN_PATHS_TO_LIST_DIR;
    assert_eq!(get_stat_count(min, 0), 0);
    assert_eq!(get_stat_count(min, min * (MAX_ENTRIES_PER_PATH - 1)), 0);
    // too few paths
    assert_eq!(get_stat_count(min - 1, 0), min - 1);
    // too many entries
    assert_eq!(get_stat_count(min, min * (MAX_ENTRIES_PER_PATH - 1) + 1), min);
  }
}
