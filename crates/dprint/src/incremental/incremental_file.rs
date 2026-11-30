use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::utils::get_bytes_hash;

use super::file_stats::FileStatEntries;
use super::file_stats::FileStatEntry;
use super::file_stats::FileStats;

/// The version of the incremental file's format, which is included in its
/// file name so a file in a different format is never read. Before this was
/// versioned, the file was JSON and didn't have the version in its name.
pub const INCREMENTAL_FILE_VERSION: u32 = 1;

const HASH_SIZE: usize = std::mem::size_of::<u64>();

struct IncrementalFileData {
  plugins_hash: u64,
  file_hashes: HashSet<u64>,
  /// For knowing the hash of a file without opening it. `None` when the stats of
  /// files aren't used.
  file_stats: Option<FileStatEntries>,
}

impl IncrementalFileData {
  pub fn new(plugins_hash: u64) -> IncrementalFileData {
    IncrementalFileData {
      plugins_hash,
      file_hashes: Default::default(),
      file_stats: Default::default(),
    }
  }

  /// Serializes the data as the plugins hash followed by the file hashes, each a
  /// little endian `u64`. When the stats of files are used, the number of file
  /// stats and then the file stats (the hashes of the path, stats and contents) are
  /// before the file hashes. These are sorted so the bytes are the same for the
  /// same data.
  fn to_bytes(&self) -> Vec<u8> {
    let mut values = Vec::with_capacity(2 + self.file_stats.as_ref().map_or(0, |s| s.len() * 3) + self.file_hashes.len());
    values.push(self.plugins_hash);
    if let Some(file_stats) = &self.file_stats {
      let mut file_stats = file_stats.iter().collect::<Vec<_>>();
      file_stats.sort_unstable_by_key(|(path_hash, _)| **path_hash);
      values.push(file_stats.len() as u64);
      for (path_hash, entry) in file_stats {
        values.extend([*path_hash, entry.stat_hash, entry.content_hash]);
      }
    }
    let file_hashes_start = values.len();
    values.extend(&self.file_hashes);
    values[file_hashes_start..].sort_unstable();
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
    Some(IncrementalFileData {
      plugins_hash,
      file_hashes: values.collect(),
      file_stats,
    })
  }
}

pub struct IncrementalFilePath {
  pub path: CanonicalizedPathBuf,
  /// Whether the file has the stats of files, which is part of its name so that
  /// only a single file ever needs to be read.
  pub use_file_stats: bool,
}

pub struct IncrementalFile<TEnvironment: Environment> {
  file_path: CanonicalizedPathBuf,
  /// The data read from the existing file, when it exists and was
  /// created with the same plugins.
  read_data: Option<IncrementalFileData>,
  write_data: Mutex<IncrementalFileData>,
  /// Whether the run only covers some of the files, in which case the hashes
  /// of the files not seen this run are kept when writing.
  is_partial_run: bool,
  file_stats: Option<FileStats<TEnvironment>>,
  environment: TEnvironment,
}

impl<TEnvironment: Environment> IncrementalFile<TEnvironment> {
  pub fn new(file_path: IncrementalFilePath, plugins_hash: u64, is_partial_run: bool, environment: TEnvironment) -> Self {
    let IncrementalFilePath {
      path: file_path,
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
      read_data,
      write_data: Mutex::new(IncrementalFileData::new(plugins_hash)),
      is_partial_run,
      environment,
    }
  }

  /// Whether `are_files_known_formatted` might know that a file is formatted or
  /// has something to remember about it.
  pub fn has_file_stats(&self) -> bool {
    self.file_stats.is_some()
  }

  /// If the files are known to be formatted without reading them. The files this
  /// isn't known for need to be read after calling this.
  pub fn are_files_known_formatted(&self, file_paths: &[PathBuf]) -> Vec<bool> {
    let Some(file_stats) = &self.file_stats else {
      return vec![false; file_paths.len()];
    };
    let mut found_files = Vec::with_capacity(file_paths.len());
    let mut known_hashes = Vec::new();
    let result = file_paths
      .iter()
      .map(|file_path| {
        let mut found_file = file_stats.find(file_path);
        // the incremental file says whether what has the hash is formatted
        found_file.content_hash = found_file
          .content_hash
          .filter(|hash| self.read_data.as_ref().is_some_and(|data| data.file_hashes.contains(hash)));
        known_hashes.extend(found_file.content_hash);
        let is_known = found_file.content_hash.is_some();
        found_files.push(found_file);
        is_known
      })
      .collect();
    file_stats.add_found(found_files);
    self.write_data.lock().file_hashes.extend(known_hashes);
    result
  }

  /// If the file text is known to be formatted.
  pub fn is_file_known_formatted(&self, file_path: &Path, file_text: &[u8]) -> bool {
    let hash = get_bytes_hash(file_text);
    if self.read_data.as_ref().is_some_and(|data| data.file_hashes.contains(&hash)) {
      // the file is the same, so save it in the write data
      self.add_to_write_data(hash);
      self.set_file_stats_hash(file_path, hash);
      true
    } else {
      false
    }
  }

  /// Stores that a file that was read is formatted.
  pub fn update_unchanged_file(&self, file_path: &Path, file_text: &[u8]) {
    let hash = get_bytes_hash(file_text);
    self.add_to_write_data(hash);
    self.set_file_stats_hash(file_path, hash);
  }

  /// Stores that the text is formatted, which isn't what was read from a file.
  pub fn update_file(&self, file_text: &[u8]) {
    let hash = get_bytes_hash(file_text);
    self.add_to_write_data(hash)
  }

  fn set_file_stats_hash(&self, file_path: &Path, hash: u64) {
    if let Some(file_stats) = &self.file_stats {
      file_stats.set_content_hash(file_path, hash);
    }
  }

  fn add_to_write_data(&self, hash: u64) {
    let mut write_data = self.write_data.lock();
    write_data.file_hashes.insert(hash);
  }

  pub fn write(&self) {
    let mut write_data = self.write_data.lock();
    write_data.file_stats = self.file_stats.as_ref().map(|file_stats| file_stats.entries(self.is_partial_run));
    if let Some(read_data) = &self.read_data {
      // don't rewrite the file when nothing new was learned, which is the case
      // when every file seen this run was already known to be formatted; this
      // keeps the file's bytes stable so a CI cache of the incremental file can
      // detect it hasn't changed
      if write_data.file_stats == read_data.file_stats && write_data.file_hashes.is_subset(&read_data.file_hashes) {
        log_debug!(self.environment, "Incremental file unchanged. Skipping write.");
        return;
      }
      // a partial run keeps the hashes of the files it didn't see, while a full
      // run writes only what it saw so the hashes of changed and deleted files
      // get pruned
      if self.is_partial_run {
        write_data.file_hashes.extend(&read_data.file_hashes);
      }
    }
    write_incremental(&self.file_path, &write_data, &self.environment);
  }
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

  #[test]
  fn serializes() {
    let mut data = IncrementalFileData {
      plugins_hash: 1,
      file_hashes: HashSet::from([6, 5]),
      file_stats: None,
    };
    assert_serializes(&data, &[1, 5, 6]);

    data.file_stats = Some(Default::default());
    assert_serializes(&data, &[1, 0, 5, 6]);

    data.file_stats = Some(FileStatEntries::from([
      (3, FileStatEntry { stat_hash: 8, content_hash: 6 }),
      (2, FileStatEntry { stat_hash: 7, content_hash: 5 }),
    ]));
    assert_serializes(&data, &[1, 2, 2, 7, 5, 3, 8, 6, 5, 6]);

    // too short, part of a hash, and a count that's more than what's there
    for use_file_stats in [false, true] {
      assert!(IncrementalFileData::from_bytes(&[], use_file_stats).is_none());
      assert!(IncrementalFileData::from_bytes(&[0; 25], use_file_stats).is_none());
    }
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1]), true).is_none());
    assert!(IncrementalFileData::from_bytes(&to_bytes(&[1, u64::MAX, 2, 7, 5]), true).is_none());
  }

  #[track_caller]
  fn assert_serializes(data: &IncrementalFileData, expected: &[u64]) {
    let bytes = data.to_bytes();
    assert_eq!(bytes, to_bytes(expected));
    let read_data = IncrementalFileData::from_bytes(&bytes, data.file_stats.is_some()).unwrap();
    assert_eq!(read_data.plugins_hash, data.plugins_hash);
    assert_eq!(read_data.file_hashes, data.file_hashes);
    assert_eq!(read_data.file_stats, data.file_stats);
  }

  fn to_bytes(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
  }
}
