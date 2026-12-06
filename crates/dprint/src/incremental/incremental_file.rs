use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::utils::FastInsecureHasher;
use crate::utils::get_bytes_hash;

use super::file_stats::FileStatEntries;
use super::file_stats::FileStatEntry;
use super::file_stats::FileStats;
use super::file_stats::PathHash;

/// The version of the incremental file's format, which is included in its
/// file name so a file in a different format is never read. Before this was
/// versioned, the file was JSON and didn't have the version in its name.
pub const INCREMENTAL_FILE_VERSION: u32 = 2;

const HASH_SIZE: usize = std::mem::size_of::<u64>();

/// The hash of each formatted file's contents by the hash of its path (see
/// `get_relative_path_hash`).
///
/// This is keyed by path because the same contents may be formatted differently
/// at another path (ex. a config override for some files or a different plugin
/// for another file extension), and so that a changed file replaces its entry
/// instead of adding another one.
type FormattedFiles = HashMap<PathHash, u64>;

struct IncrementalFileData {
  plugins_hash: u64,
  formatted_files: FormattedFiles,
  /// For knowing the hash of a file without opening it. `None` when the stats of
  /// files aren't used.
  file_stats: Option<FileStatEntries>,
}

impl IncrementalFileData {
  pub fn new(plugins_hash: u64) -> IncrementalFileData {
    IncrementalFileData {
      plugins_hash,
      formatted_files: Default::default(),
      file_stats: Default::default(),
    }
  }

  /// Serializes the data as the plugins hash followed by the formatted files (the
  /// hashes of the path and contents), each a little endian `u64`. When the stats
  /// of files are used, the number of file stats and then the file stats (the
  /// hashes of the path, stats and contents) are before the formatted files. These
  /// are sorted by path hash so the bytes are the same for the same data.
  fn to_bytes(&self) -> Vec<u8> {
    let file_stats_len = self.file_stats.as_ref().map_or(0, |s| 1 + s.len() * 3);
    let mut values = Vec::with_capacity(1 + file_stats_len + self.formatted_files.len() * 2);
    values.push(self.plugins_hash);
    if let Some(file_stats) = &self.file_stats {
      let mut file_stats = file_stats.iter().collect::<Vec<_>>();
      file_stats.sort_unstable_by_key(|(path_hash, _)| **path_hash);
      values.push(file_stats.len() as u64);
      for (path_hash, entry) in file_stats {
        values.extend([*path_hash, entry.stat_hash, entry.content_hash]);
      }
    }
    let mut formatted_files = self.formatted_files.iter().collect::<Vec<_>>();
    formatted_files.sort_unstable_by_key(|(path_hash, _)| **path_hash);
    for (path_hash, content_hash) in formatted_files {
      values.extend([*path_hash, *content_hash]);
    }
    let mut bytes = Vec::with_capacity(values.len() * HASH_SIZE);
    for value in values {
      bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
  }

  fn from_bytes(bytes: &[u8], use_file_stats: bool) -> Option<IncrementalFileData> {
    if !bytes.len().is_multiple_of(HASH_SIZE) {
      return None;
    }
    let mut values = bytes.chunks_exact(HASH_SIZE).map(|chunk| u64::from_le_bytes(chunk.try_into().unwrap()));
    let plugins_hash = values.next()?;
    let file_stats = if use_file_stats {
      let count = values.next()?;
      // don't trust the count for how much to allocate
      let mut file_stats = FileStatEntries::with_capacity(count.min(values.len() as u64) as usize);
      for _ in 0..count {
        let path_hash = values.next()?;
        let entry = FileStatEntry {
          stat_hash: values.next()?,
          content_hash: values.next()?,
        };
        file_stats.insert(path_hash, entry);
      }
      Some(file_stats)
    } else {
      None
    };
    let mut formatted_files = FormattedFiles::with_capacity(values.len() / 2);
    while let Some(path_hash) = values.next() {
      formatted_files.insert(path_hash, values.next()?);
    }
    Some(IncrementalFileData {
      plugins_hash,
      formatted_files,
      file_stats,
    })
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
      file_stats: use_file_stats.then(|| {
        let read_entries = read_data.as_ref().and_then(|data| data.file_stats.clone()).unwrap_or_default();
        FileStats::new(read_entries, &environment)
      }),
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
    if self.is_known_formatted_by_stats(file_path, path_hash) {
      return Ok(None);
    }
    let file_text = self.environment.read_file_bytes(file_path)?;
    let content_hash = get_bytes_hash(&file_text);
    if !self.was_formatted(path_hash, content_hash) {
      return Ok(Some(file_text));
    }
    // the file is the same, so save it in the write data
    self.add_to_write_data(path_hash, content_hash);
    self.set_file_stats_hash(path_hash, content_hash);
    Ok(None)
  }

  /// Stores that a file that was read is formatted.
  pub fn update_unchanged_file(&self, file_path: &Path, file_text: &[u8]) {
    let path_hash = get_relative_path_hash(&self.base_path, file_path);
    let content_hash = get_bytes_hash(file_text);
    self.add_to_write_data(path_hash, content_hash);
    self.set_file_stats_hash(path_hash, content_hash);
  }

  /// Stores that the text is formatted, which isn't what was read from a file.
  pub fn update_file(&self, file_path: &Path, file_text: &[u8]) {
    let path_hash = get_relative_path_hash(&self.base_path, file_path);
    self.add_to_write_data(path_hash, get_bytes_hash(file_text));
  }

  /// This needs to be done before opening the file, because opening it is what's
  /// slow on macOS. Opening it and then using the file's stats saves almost nothing.
  fn is_known_formatted_by_stats(&self, file_path: &Path, path_hash: PathHash) -> bool {
    let Some(file_stats) = &self.file_stats else {
      return false;
    };
    let mut found_file = file_stats.find(file_path, path_hash);
    // the stats only say what the hash is and not whether what has it is formatted
    found_file.content_hash = found_file.content_hash.filter(|hash| self.was_formatted(path_hash, *hash));
    let content_hash = found_file.content_hash;
    file_stats.add_found(found_file);
    if let Some(hash) = content_hash {
      self.add_to_write_data(path_hash, hash);
    }
    content_hash.is_some()
  }

  fn was_formatted(&self, path_hash: PathHash, content_hash: u64) -> bool {
    self
      .read_data
      .as_ref()
      .is_some_and(|data| data.formatted_files.get(&path_hash) == Some(&content_hash))
  }

  fn set_file_stats_hash(&self, path_hash: PathHash, content_hash: u64) {
    if let Some(file_stats) = &self.file_stats {
      file_stats.set_content_hash(path_hash, content_hash);
    }
  }

  fn add_to_write_data(&self, path_hash: PathHash, content_hash: u64) {
    let mut write_data = self.write_data.lock();
    write_data.formatted_files.insert(path_hash, content_hash);
  }

  pub fn write(&self) {
    let mut write_data = self.write_data.lock();
    write_data.file_stats = self.file_stats.as_ref().map(|file_stats| file_stats.entries(self.is_partial_run));
    if let Some(read_data) = &self.read_data {
      // don't rewrite the file when nothing new was learned, which is the case
      // when every file seen this run was already known to be formatted; this
      // keeps the file's bytes stable so a CI cache of the incremental file can
      // detect it hasn't changed
      let has_new_files = write_data
        .formatted_files
        .iter()
        .any(|(path_hash, content_hash)| read_data.formatted_files.get(path_hash) != Some(content_hash));
      if !has_new_files && write_data.file_stats == read_data.file_stats {
        log_debug!(self.environment, "Incremental file unchanged. Skipping write.");
        return;
      }
      // a partial run keeps the entries of the files it didn't see, while a full
      // run writes only what it saw so the entries of deleted files get pruned
      // (a changed file replaces its entry either way)
      if self.is_partial_run {
        for (path_hash, content_hash) in &read_data.formatted_files {
          write_data.formatted_files.entry(*path_hash).or_insert(*content_hash);
        }
      }
    }
    write_incremental(&self.file_path, &write_data, &self.environment);
  }
}

/// Gets the hash of a file's path relative to the config directory, so that the
/// entries are still found after the directory is moved.
pub(super) fn get_relative_path_hash(base_path: &Path, file_path: &Path) -> PathHash {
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

fn write_incremental(file_path: impl AsRef<Path>, file_data: &IncrementalFileData, environment: &impl Environment) {
  if let Err(err) = environment.atomic_write_file_bytes(&file_path, &file_data.to_bytes()) {
    log_warn!(environment, "Error saving incremental file {}: {}", file_path.as_ref().display(), err);
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironment;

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
      IncrementalFileData::from_bytes(&environment.read_file_bytes("/incremental").unwrap(), false)
        .unwrap()
        .formatted_files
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
    assert_eq!(
      formatted_files[&get_relative_path_hash(Path::new("/"), Path::new("/a.txt"))],
      get_bytes_hash(b"changed")
    );

    // both files are known to be formatted
    let file = new_file(true);
    assert_eq!(file.read_file(Path::new("/a.txt")).unwrap(), None);
    assert_eq!(file.read_file(Path::new("/b.txt")).unwrap(), None);
  }

  #[test]
  fn serializes() {
    let mut data = IncrementalFileData {
      plugins_hash: 1,
      formatted_files: FormattedFiles::from([(6, 9), (5, 8)]),
      file_stats: None,
    };
    assert_serializes(&data, &[1, 5, 8, 6, 9]);

    data.file_stats = Some(Default::default());
    assert_serializes(&data, &[1, 0, 5, 8, 6, 9]);

    data.file_stats = Some(FileStatEntries::from([
      (3, FileStatEntry { stat_hash: 8, content_hash: 6 }),
      (2, FileStatEntry { stat_hash: 7, content_hash: 5 }),
    ]));
    assert_serializes(&data, &[1, 2, 2, 7, 5, 3, 8, 6, 5, 8, 6, 9]);

    // too short, part of a hash, a count that's more than what's there, and a
    // path hash without a content hash
    for use_file_stats in [false, true] {
      assert!(IncrementalFileData::from_bytes(&[], use_file_stats).is_none());
      assert!(IncrementalFileData::from_bytes(&[0; 25], use_file_stats).is_none());
    }
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1]), true).is_none());
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1, u64::MAX, 2, 7, 5]), true).is_none());
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1, 5, 8, 6]), false).is_none());
  }

  #[track_caller]
  fn assert_serializes(data: &IncrementalFileData, expected: &[u64]) {
    let bytes = data.to_bytes();
    assert_eq!(bytes, to_bytes(expected));
    let read_data = IncrementalFileData::from_bytes(&bytes, data.file_stats.is_some()).unwrap();
    assert_eq!(read_data.plugins_hash, data.plugins_hash);
    assert_eq!(read_data.formatted_files, data.formatted_files);
    assert_eq!(read_data.file_stats, data.file_stats);
  }

  fn to_bytes(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
  }
}
