use std::path::Path;
use std::time::SystemTime;

use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;

/// What says that a file might have changed.
pub struct FileStat {
  pub size: u64,
  pub modified: SystemTime,
  /// Unlike the modified time, this can't easily be set to a previous time.
  pub changed: SystemTime,
  pub file_id: u128,
  pub device_id: u64,
}

impl FileStat {
  /// Gets the stat or `None` when it's not a file or can't be determined.
  pub fn from_symlink_metadata(sys: &impl FsMetadata, path: &Path) -> Option<Self> {
    let metadata = sys.fs_symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
      return None; // what a symlink points at could change
    }
    Some(Self {
      size: metadata.len(),
      modified: metadata.modified().ok()?,
      changed: metadata.changed().ok()?,
      file_id: metadata.ino().unwrap_or(0).into(),
      device_id: metadata.dev().unwrap_or(0),
    })
  }
}

/// Whether a file's stat can be found without opening the file.
pub fn has_fast_file_stat() -> bool {
  #[cfg(windows)]
  return windows::get_file_information_by_name().is_some();
  #[cfg(not(windows))]
  true
}

/// Stats a file on the real file system.
pub fn real_file_stat(path: &Path) -> Option<FileStat> {
  #[cfg(windows)]
  return windows::file_stat(path);
  #[cfg(not(windows))]
  FileStat::from_symlink_metadata(&sys_traits::impls::RealSys, path)
}

#[cfg(windows)]
mod windows {
  use std::ffi::c_void;
  use std::os::windows::ffi::OsStrExt;
  use std::path::Path;
  use std::sync::OnceLock;
  use std::time::Duration;
  use std::time::SystemTime;

  use super::FileStat;

  type GetFileInformationByName = unsafe extern "system" fn(file_name: *const u16, class: i32, info: *mut c_void, info_size: u32) -> i32;

  const FILE_STAT_BASIC_BY_NAME_INFO: i32 = 3;
  const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
  const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

  /// `FILE_STAT_BASIC_INFORMATION`
  #[repr(C)]
  #[derive(Default)]
  struct FileStatBasicInformation {
    file_id: i64,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    allocation_size: i64,
    end_of_file: i64,
    file_attributes: u32,
    reparse_tag: u32,
    number_of_links: u32,
    device_type: u32,
    device_characteristics: u32,
    reserved: u32,
    volume_serial_number: i64,
    file_id_128: [u8; 16],
  }

  const _: () = assert!(std::mem::size_of::<FileStatBasicInformation>() == 104);

  /// Uses `GetFileInformationByName` because getting the metadata any other way opens
  /// the file, which can be slower than reading it (ex. because of filter drivers).
  pub fn file_stat(path: &Path) -> Option<FileStat> {
    let get_file_information_by_name = get_file_information_by_name()?;
    let mut path = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if path.contains(&0) {
      return None;
    }
    path.push(0);
    let mut info = FileStatBasicInformation::default();
    // SAFETY: the path is null terminated and the size is the size of the struct for the class
    let success = unsafe {
      get_file_information_by_name(
        path.as_ptr(),
        FILE_STAT_BASIC_BY_NAME_INFO,
        (&raw mut info).cast(),
        std::mem::size_of::<FileStatBasicInformation>() as u32,
      )
    };
    // what a symlink points at could change
    if success == 0 || info.file_attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
      return None;
    }
    Some(FileStat {
      size: info.end_of_file.try_into().ok()?,
      modified: to_system_time(info.last_write_time)?,
      changed: to_system_time(info.change_time)?,
      file_id: u128::from_le_bytes(info.file_id_128),
      device_id: info.volume_serial_number as u64,
    })
  }

  /// This only exists in Windows 11 24H2, Windows Server 2025, and above.
  pub fn get_file_information_by_name() -> Option<GetFileInformationByName> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
      fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
      fn GetProcAddress(module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    }

    static FUNCTION: OnceLock<Option<GetFileInformationByName>> = OnceLock::new();
    *FUNCTION.get_or_init(|| {
      let module_name = "kernelbase.dll\0".encode_utf16().collect::<Vec<_>>();
      // SAFETY: the names are null terminated, the module is never unloaded, and the
      // function has this signature
      unsafe {
        let module = GetModuleHandleW(module_name.as_ptr());
        if module.is_null() {
          return None;
        }
        let function = GetProcAddress(module, c"GetFileInformationByName".as_ptr().cast());
        if function.is_null() {
          None
        } else {
          Some(std::mem::transmute::<*mut c_void, GetFileInformationByName>(function))
        }
      }
    })
  }

  /// `None` when the file system doesn't have the time.
  fn to_system_time(file_time: i64) -> Option<SystemTime> {
    const UNIX_EPOCH_SECS: u64 = 11_644_473_600;
    let file_time = u64::try_from(file_time).ok().filter(|time| *time > 0)?;
    let duration = Duration::new(file_time / 10_000_000, (file_time % 10_000_000) as u32 * 100);
    SystemTime::UNIX_EPOCH.checked_add(duration.checked_sub(Duration::from_secs(UNIX_EPOCH_SECS))?)
  }
}
