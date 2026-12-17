use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::utils::FastInsecureHasher;
use crate::utils::get_bytes_hash;

use super::file_stats::FileStats;
use super::file_stats::PathHash;
use super::file_stats::StatHash;

/// The version of the incremental file's format, which is included in its
/// file name so a file in a different format is never read. Before this was
/// versioned, the file was JSON and didn't have the version in its name.
pub const INCREMENTAL_FILE_VERSION: u32 = 2;

const HASH_SIZE: usize = std::mem::size_of::<u64>();

/// The stored value for a stat hash that isn't known.
const NO_STAT_HASH: StatHash = 0;

/// The formatted files by the hash of their path (see `get_relative_path_hash`).
///
/// This is keyed by path because the same contents may be formatted differently
/// at another path (ex. a config override for some files or a different plugin
/// for another file extension), and so that a changed file replaces its entry
/// instead of adding another one.
type FormattedFiles = HashMap<PathHash, FormattedFile>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FormattedFile {
  content_hash: u64,
  /// The hash of the file's stats, for knowing it wasn't changed without opening
  /// it. `None` when the stats of files aren't used or can't be trusted.
  stat_hash: Option<StatHash>,
}

struct IncrementalFileData {
  plugins_hash: u64,
  formatted_files: FormattedFiles,
}

impl IncrementalFileData {
  pub fn new(plugins_hash: u64) -> IncrementalFileData {
    IncrementalFileData {
      plugins_hash,
      formatted_files: Default::default(),
    }
  }

  /// Serializes the data as the plugins hash followed by the path hash and content
  /// hash of each formatted file, each a little endian `u64`. When the stats of
  /// files are used, each file's stat hash follows its content hash. The files are
  /// sorted by path hash so the bytes are the same for the same data.
  fn to_bytes(&self, use_file_stats: bool) -> Vec<u8> {
    let values_per_file = if use_file_stats { 3 } else { 2 };
    let mut formatted_files = self.formatted_files.iter().collect::<Vec<_>>();
    formatted_files.sort_unstable_by_key(|(path_hash, _)| **path_hash);
    let mut bytes = Vec::with_capacity((1 + formatted_files.len() * values_per_file) * HASH_SIZE);
    bytes.extend_from_slice(&self.plugins_hash.to_le_bytes());
    for (path_hash, file) in formatted_files {
      bytes.extend_from_slice(&path_hash.to_le_bytes());
      bytes.extend_from_slice(&file.content_hash.to_le_bytes());
      if use_file_stats {
        bytes.extend_from_slice(&file.stat_hash.unwrap_or(NO_STAT_HASH).to_le_bytes());
      }
    }
    bytes
  }

  fn from_bytes(bytes: &[u8], use_file_stats: bool) -> Option<IncrementalFileData> {
    if !bytes.len().is_multiple_of(HASH_SIZE) {
      return None;
    }
    let mut values = bytes.as_chunks::<HASH_SIZE>().0.iter().map(|chunk| u64::from_le_bytes(*chunk));
    let plugins_hash = values.next()?;
    let values_per_file = if use_file_stats { 3 } else { 2 };
    let mut formatted_files = FormattedFiles::with_capacity(values.len() / values_per_file);
    while let Some(path_hash) = values.next() {
      let content_hash = values.next()?;
      let stat_hash = if use_file_stats {
        Some(values.next()?).filter(|hash| *hash != NO_STAT_HASH)
      } else {
        None
      };
      formatted_files.insert(path_hash, FormattedFile { content_hash, stat_hash });
    }
    Some(IncrementalFileData { plugins_hash, formatted_files })
  }
}

pub struct IncrementalFilePath {
  pub path: CanonicalizedPathBuf,
  /// The directory of the configuration.
  pub base_path: CanonicalizedPathBuf,
  /// Whether the file has the stats of files, which is part of its name so that
  /// only a single file ever needs to be read.
  pub use_file_stats: bool,
}

pub struct IncrementalFile<TEnvironment: Environment> {
  file_path: CanonicalizedPathBuf,
  /// The directory of the configuration.
  base_path: PathBuf,
  /// The data read from the existing file, when it exists and was
  /// created with the same plugins.
  read_data: Option<IncrementalFileData>,
  write_data: Mutex<IncrementalFileData>,
  /// Whether the run only covers some of the files, in which case the entries
  /// of the files not seen this run are kept when writing.
  is_partial_run: bool,
  file_stats: Option<FileStats<TEnvironment>>,
  environment: TEnvironment,
}

impl<TEnvironment: Environment> IncrementalFile<TEnvironment> {
  pub fn new(file_path: IncrementalFilePath, plugins_hash: u64, is_partial_run: bool, environment: TEnvironment) -> Self {
    let IncrementalFilePath {
      path: file_path,
      base_path,
      use_file_stats,
    } = file_path;
    let read_data = read_incremental(&file_path, use_file_stats, &environment).and_then(|read_data| {
      if read_data.plugins_hash == plugins_hash {
        Some(read_data)
      } else {
        log_debug!(environment, "Plugins changed. Creating new incremental file.");
        None
      }
    });
    IncrementalFile {
      file_stats: use_file_stats.then(|| FileStats::new(&environment)),
      file_path,
      base_path: base_path.into_path_buf(),
      read_data,
      write_data: Mutex::new(IncrementalFileData::new(plugins_hash)),
      is_partial_run,
      environment,
    }
  }

  /// Reads the file or returns `None` when it's known to be formatted.
  pub fn read_file(&self, file_path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let path_hash = get_relative_path_hash(&self.base_path, file_path);
    let known_file = self.read_data.as_ref().and_then(|data| data.formatted_files.get(&path_hash));
    // this needs to be done before opening the file, because opening it is what's
    // slow on macOS; opening it and then using the file's stats saves almost nothing
    let stat_hash = self.file_stats.as_ref().and_then(|file_stats| file_stats.get_stat_hash(file_path));
    if let Some(known_file) = known_file
      && stat_hash.is_some()
      && known_file.stat_hash == stat_hash
    {
      self.add_to_write_data(path_hash, *known_file);
      return Ok(None);
    }
    let file_text = self.environment.read_file_bytes(file_path)?;
    let content_hash = get_bytes_hash(&file_text);
    if known_file.is_some_and(|known_file| known_file.content_hash == content_hash) {
      // the file is the same, so save it in the write data
      self.add_to_write_data(path_hash, FormattedFile { content_hash, stat_hash });
      return Ok(None);
    }
    if let Some(file_stats) = &self.file_stats
      && let Some(stat_hash) = stat_hash
    {
      file_stats.set_found(path_hash, stat_hash);
    }
    Ok(Some(file_text))
  }

  /// Stores that a file that was read is formatted.
  pub fn update_unchanged_file(&self, file_path: &Path, file_text: &[u8]) {
    let path_hash = get_relative_path_hash(&self.base_path, file_path);
    let stat_hash = self.file_stats.as_ref().and_then(|file_stats| file_stats.take_found(path_hash));
    let content_hash = get_bytes_hash(file_text);
    self.add_to_write_data(path_hash, FormattedFile { content_hash, stat_hash });
  }

  /// Stores that the text is formatted, which isn't what was read from a file.
  pub fn update_file(&self, file_path: &Path, file_text: &[u8]) {
    let path_hash = get_relative_path_hash(&self.base_path, file_path);
    // the stats from before the file was written are no longer its stats
    if let Some(file_stats) = &self.file_stats {
      file_stats.take_found(path_hash);
    }
    let content_hash = get_bytes_hash(file_text);
    self.add_to_write_data(path_hash, FormattedFile { content_hash, stat_hash: None });
  }

  fn add_to_write_data(&self, path_hash: PathHash, file: FormattedFile) {
    let mut write_data = self.write_data.lock();
    write_data.formatted_files.insert(path_hash, file);
  }

  pub fn write(&self) {
    let mut write_data = self.write_data.lock();
    if let Some(read_data) = &self.read_data {
      // don't rewrite the file when nothing new was learned, which is the case
      // when every file seen this run was already known to be formatted; this
      // keeps the file's bytes stable so a CI cache of the incremental file can
      // detect it hasn't changed
      let has_new_files = write_data
        .formatted_files
        .iter()
        .any(|(path_hash, file)| read_data.formatted_files.get(path_hash) != Some(file));
      if !has_new_files {
        log_debug!(self.environment, "Incremental file unchanged. Skipping write.");
        return;
      }
      // a partial run keeps the entries of the files it didn't see, while a full
      // run writes only what it saw so the entries of deleted files get pruned
      // (a changed file replaces its entry either way)
      if self.is_partial_run {
        for (path_hash, file) in &read_data.formatted_files {
          write_data.formatted_files.entry(*path_hash).or_insert(*file);
        }
      }
    }
    write_incremental(&self.file_path, &write_data, self.file_stats.is_some(), &self.environment);
  }
}

/// Gets the hash of a file's path relative to the config directory, so that the
/// entries are still found after the directory is moved.
fn get_relative_path_hash(base_path: &Path, file_path: &Path) -> PathHash {
  let relative_path = file_path.strip_prefix(base_path).unwrap_or(file_path);
  let mut hasher = FastInsecureHasher::default();
  // hashed by component so that it's the same with either path separator, because
  // the incremental file in node_modules may be shared between Windows and WSL
  for component in relative_path.components() {
    let bytes = component.as_os_str().as_encoded_bytes();
    // the lengths separate the components
    hasher.write_usize(bytes.len());
    hasher.write(bytes);
  }
  hasher.finish()
}

fn read_incremental(file_path: impl AsRef<Path>, use_file_stats: bool, environment: &impl Environment) -> Option<IncrementalFileData> {
  let bytes = match environment.read_file_bytes(&file_path) {
    Ok(bytes) => bytes,
    Err(err) => {
      if environment.path_exists(&file_path) {
        log_warn!(environment, "Error reading incremental file {}: {}", file_path.as_ref().display(), err);
      }
      return None;
    }
  };

  let file_data = IncrementalFileData::from_bytes(&bytes, use_file_stats);
  if file_data.is_none() {
    log_warn!(
      environment,
      "Error reading incremental file {}: The file is corrupt.",
      file_path.as_ref().display()
    );
  }
  file_data
}

fn write_incremental(file_path: impl AsRef<Path>, file_data: &IncrementalFileData, use_file_stats: bool, environment: &impl Environment) {
  if let Err(err) = environment.atomic_write_file_bytes(&file_path, &file_data.to_bytes(use_file_stats)) {
    log_warn!(environment, "Error saving incremental file {}: {}", file_path.as_ref().display(), err);
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::RealEnvironment;
  use crate::environment::RealEnvironmentOptions;
  use crate::environment::TestEnvironment;
  use crate::utils::LogLevel;

  #[test]
  fn relative_path_hash_is_same_for_either_path_separator() {
    let base_path = Path::new("/base");
    let hash = get_relative_path_hash(base_path, Path::new("/base/src/a.json"));
    assert_eq!(get_relative_path_hash(Path::new("/other"), Path::new("/other/src/a.json")), hash);
    // joined with a backslash on Windows, where both are separators
    let native_path = ["/base", "src", "a.json"].iter().collect::<PathBuf>();
    assert_eq!(get_relative_path_hash(base_path, &native_path), hash);
    assert_ne!(get_relative_path_hash(base_path, Path::new("/base/src/b.json")), hash);
    assert_ne!(get_relative_path_hash(base_path, Path::new("/base/srca.json")), hash);
  }

  #[test]
  fn partial_run_replaces_a_changed_file() {
    let environment = TestEnvironment::new();
    environment.write_file("/a.txt", "a").unwrap();
    environment.write_file("/b.txt", "b").unwrap();
    let new_file = |is_partial_run: bool| {
      IncrementalFile::new(
        IncrementalFilePath {
          path: environment.canonicalize_maybe_not_exists("/incremental").unwrap(),
          base_path: environment.canonicalize("/").unwrap(),
          use_file_stats: false,
        },
        1,
        is_partial_run,
        environment.clone(),
      )
    };
    let read_formatted_files = || {
      let bytes = environment.read_file_bytes("/incremental").unwrap();
      IncrementalFileData::from_bytes(&bytes, false).unwrap().formatted_files
    };

    let file = new_file(false);
    for path in ["/a.txt", "/b.txt"] {
      let text = file.read_file(Path::new(path)).unwrap().unwrap();
      file.update_unchanged_file(Path::new(path), &text);
    }
    file.write();
    assert_eq!(read_formatted_files().len(), 2);

    // a partial run that sees a changed file replaces its entry and keeps the other one
    environment.write_file("/a.txt", "changed").unwrap();
    let file = new_file(true);
    let text = file.read_file(Path::new("/a.txt")).unwrap().unwrap();
    file.update_unchanged_file(Path::new("/a.txt"), &text);
    file.write();
    let formatted_files = read_formatted_files();
    assert_eq!(formatted_files.len(), 2);
    let a_path_hash = get_relative_path_hash(Path::new("/"), Path::new("/a.txt"));
    assert_eq!(formatted_files[&a_path_hash].content_hash, get_bytes_hash(b"changed"));

    // both files are known to be formatted
    let file = new_file(true);
    assert_eq!(file.read_file(Path::new("/a.txt")).unwrap(), None);
    assert_eq!(file.read_file(Path::new("/b.txt")).unwrap(), None);
  }

  #[test]
  fn knows_unchanged_file_is_formatted_by_its_stats() {
    if !crate::utils::has_fast_file_stat() {
      return;
    }
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      ..Default::default()
    })
    .unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    let dir = environment.canonicalize(temp_dir.path()).unwrap();
    let file_path = dir.join("a.txt");
    let incremental_path = dir.join("incremental");
    std::fs::write(&file_path, "a").unwrap();
    // wait for the file's stats to be trusted
    std::thread::sleep(std::time::Duration::from_millis(3_100));
    let new_file = || {
      IncrementalFile::new(
        IncrementalFilePath {
          path: environment.canonicalize_maybe_not_exists(&incremental_path).unwrap(),
          base_path: dir.clone(),
          use_file_stats: true,
        },
        1,
        false,
        environment.clone(),
      )
    };

    let file = new_file();
    let text = file.read_file(&file_path).unwrap().unwrap();
    file.update_unchanged_file(&file_path, &text);
    file.write();

    // with a content hash that doesn't match, the file is only known to be
    // formatted when it isn't read
    let mut data = IncrementalFileData::from_bytes(&std::fs::read(&incremental_path).unwrap(), true).unwrap();
    let formatted_file = data.formatted_files.values_mut().next().unwrap();
    assert!(formatted_file.stat_hash.is_some());
    formatted_file.content_hash = 0;
    std::fs::write(&incremental_path, data.to_bytes(true)).unwrap();
    assert_eq!(new_file().read_file(&file_path).unwrap(), None);

    // a changed file is read
    std::fs::write(&file_path, "b").unwrap();
    assert!(new_file().read_file(&file_path).unwrap().is_some());
  }

  #[test]
  fn serializes() {
    let file = |content_hash: u64, stat_hash: Option<StatHash>| FormattedFile { content_hash, stat_hash };
    let data = IncrementalFileData {
      plugins_hash: 1,
      formatted_files: FormattedFiles::from([(6, file(9, Some(4))), (5, file(8, None))]),
    };
    assert_serializes(&data, false, &[1, 5, 8, 6, 9]);
    assert_serializes(&data, true, &[1, 5, 8, NO_STAT_HASH, 6, 9, 4]);

    // too short, part of a hash, and a file that's missing a hash
    for use_file_stats in [false, true] {
      assert!(IncrementalFileData::from_bytes(&[], use_file_stats).is_none());
      assert!(IncrementalFileData::from_bytes(&[0; 25], use_file_stats).is_none());
      assert!(IncrementalFileData::from_bytes(&to_bytes(&[1, 5]), use_file_stats).is_none());
    }
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1, 5, 8, 6, 9]), true).is_none());
  }

  #[track_caller]
  fn assert_serializes(data: &IncrementalFileData, use_file_stats: bool, expected: &[u64]) {
    let bytes = data.to_bytes(use_file_stats);
    assert_eq!(bytes, to_bytes(expected));
    let read_data = IncrementalFileData::from_bytes(&bytes, use_file_stats).unwrap();
    assert_eq!(read_data.plugins_hash, data.plugins_hash);
    let expected_files = if use_file_stats {
      data.formatted_files.clone()
    } else {
      // the stats aren't stored
      data
        .formatted_files
        .iter()
        .map(|(path_hash, file)| (*path_hash, FormattedFile { stat_hash: None, ..*file }))
        .collect()
    };
    assert_eq!(read_data.formatted_files, expected_files);
  }

  fn to_bytes(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
  }
}
