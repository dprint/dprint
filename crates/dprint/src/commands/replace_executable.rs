use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use sys_traits::FsFileSyncAll;
use sys_traits::FsOpen;
use sys_traits::OpenOptions;

use crate::environment::Environment;
use crate::environment::FilePermissions;
use crate::utils::fs::get_atomic_path;

/// Replaces the executable with one that `validate` succeeds for.
///
/// The executable isn't touched until the new one was completely written beside
/// it and validated, so there's a working one at the path when this fails.
pub fn replace_executable<TEnvironment: Environment>(
  environment: &TEnvironment,
  exe_path: &Path,
  bytes: &[u8],
  permissions: FilePermissions,
  validate: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
  let temp_file = TempFile::create(environment, exe_path, bytes)?;
  environment.set_file_permissions(&temp_file.path, permissions)?;
  validate(&temp_file.path).context("Error validating new executable.")?;
  if cfg!(windows) {
    replace_running(environment, &temp_file.path, exe_path)
  } else {
    // this replaces it in a single operation
    Ok(environment.rename(&temp_file.path, exe_path)?)
  }
}

/// Replaces an executable that may be running on Windows, where it can be renamed
/// but not replaced.
fn replace_running(environment: &impl Environment, new_path: &Path, exe_path: &Path) -> Result<()> {
  let old_path = exe_path.with_extension("old.exe");
  environment.rename(exe_path, &old_path)?;
  if let Err(err) = environment.rename(new_path, exe_path) {
    environment.rename(&old_path, exe_path).with_context(|| {
      format!(
        "Upgrade error: {:#}\nError upgrading and then error restoring. The previous executable is at {}",
        err,
        old_path.display()
      )
    })?;
    return Err(err.into());
  }
  // it would be nice if we could delete the old executable here,
  // but we need it in order to keep running the current executable
  Ok(())
}

/// A file that's deleted when dropped, if it's still there.
struct TempFile<'a, TEnvironment: Environment> {
  environment: &'a TEnvironment,
  path: PathBuf,
}

impl<'a, TEnvironment: Environment> TempFile<'a, TEnvironment> {
  pub fn create(environment: &'a TEnvironment, exe_path: &Path, bytes: &[u8]) -> Result<Self> {
    // in the same directory so that it can be renamed to the executable
    let mut path = get_atomic_path(environment, exe_path);
    if cfg!(windows) {
      path.add_extension("exe");
    }
    // IMPORTANT: Fail when there's already something there, which includes a
    // symlink, instead of writing to what someone else created.
    let mut options = OpenOptions::new();
    options.write = true;
    options.create = true; // only necessary for the in memory file system
    options.create_new = true;
    options.mode = Some(0o700);
    let mut file = environment
      .fs_open(&path, &options)
      .with_context(|| format!("Error creating {}. Check the permission of the directory.", path.display()))?;
    // created before writing so that it's deleted when that fails
    let temp_file = TempFile { environment, path };
    file
      .write_all(bytes)
      .and_then(|()| file.fs_file_sync_all())
      .with_context(|| format!("Error writing {}", temp_file.path.display()))?;
    Ok(temp_file)
  }
}

impl<TEnvironment: Environment> Drop for TempFile<'_, TEnvironment> {
  fn drop(&mut self) {
    // it won't be there when it was renamed
    _ = self.environment.remove_file(&self.path);
  }
}

#[cfg(test)]
mod test {
  use anyhow::bail;

  use crate::environment::TestEnvironment;
  use crate::environment::TestFilePermissions;
  use crate::utils::fs::DirEntry;

  use super::*;

  const EXE_PATH: &str = "/bin/dprint.exe";

  #[test]
  fn replaces_after_validating() {
    let environment = create_environment();
    replace(&environment, |path| {
      // the new one is complete and the old one is still there
      assert_eq!(path.parent(), Path::new(EXE_PATH).parent());
      assert_eq!(environment.read_file(path).unwrap(), "new");
      assert_eq!(environment.read_file(EXE_PATH).unwrap(), "old");
      Ok(())
    })
    .unwrap();
    assert_eq!(environment.read_file(EXE_PATH).unwrap(), "new");
    let expected = if cfg!(windows) {
      vec!["dprint.exe", "dprint.old.exe"]
    } else {
      vec!["dprint.exe"]
    };
    assert_eq!(file_names(&environment), expected);
  }

  #[test]
  fn keeps_executable_when_validating_fails() {
    let environment = create_environment();
    let err = replace(&environment, |_| bail!("Failed.")).unwrap_err();
    assert_eq!(format!("{:#}", err), "Error validating new executable.: Failed.");
    assert_unchanged(&environment);
  }

  #[test]
  fn keeps_executable_when_validating_panics() {
    let environment = create_environment();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replace(&environment, |_| panic!("Failed."))));
    assert!(result.is_err());
    assert_unchanged(&environment);
  }

  #[test]
  fn keeps_executable_when_renaming_fails() {
    let environment = create_environment();
    // causes the rename of the new executable to fail
    replace(&environment, |path| Ok(environment.remove_file(path)?)).unwrap_err();
    assert_unchanged(&environment);
  }

  fn replace(environment: &TestEnvironment, validate: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let permissions = FilePermissions::Test(TestFilePermissions { readonly: false });
    replace_executable(environment, Path::new(EXE_PATH), b"new", permissions, validate)
  }

  fn create_environment() -> TestEnvironment {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/bin").unwrap();
    environment.write_file(EXE_PATH, "old").unwrap();
    environment
  }

  fn assert_unchanged(environment: &TestEnvironment) {
    assert_eq!(environment.read_file(EXE_PATH).unwrap(), "old");
    assert_eq!(file_names(environment), vec!["dprint.exe"]);
  }

  fn file_names(environment: &TestEnvironment) -> Vec<String> {
    let mut names = crate::utils::fs::collect_dir_entries(environment, Path::new("/bin"))
      .unwrap()
      .into_iter()
      .map(|entry| match entry {
        DirEntry::File { path, .. } | DirEntry::Directory(path) => path.file_name().unwrap().to_string_lossy().into_owned(),
      })
      .collect::<Vec<_>>();
    names.sort();
    names
  }
}
