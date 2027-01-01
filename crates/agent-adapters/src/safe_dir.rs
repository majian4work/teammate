//! Anchored, link-refusing directories for per-pane wiring writes.
//!
//! Every directory from the trusted anchor (the daemon's `data_dir`) down to the files a launch
//! writes is opened one level at a time and refused when it is a symlink or (Windows) a junction
//! / other reparse point:
//! - **Unix**: each level is an `O_DIRECTORY | O_NOFOLLOW` dirfd, and every create / replace /
//!   delete is `*at()`-relative to the already-verified parent fd, so swapping a verified
//!   directory for a link afterwards cannot redirect a write.
//! - **Windows**: the same shape through `NtCreateFile` with `OBJECT_ATTRIBUTES.RootDirectory`
//!   set to the already-verified parent handle and `FILE_OPEN_REPARSE_POINT`: every child
//!   directory, leaf file, and delete is resolved as one name relative to that handle (never
//!   as a full path again), so a verified directory later renamed, replaced, or turned into a
//!   junction in place cannot redirect a write. Each handle's attributes are checked through
//!   the handle itself, leaf files are created with `FILE_CREATE`, and handles are held
//!   without `FILE_SHARE_DELETE`, which additionally pins the chain against rename / delete.

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

/// A verified real directory, held open for the lifetime of the value.
pub(crate) struct SafeDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

/// Open `<data_dir>/agent-hooks/<pane_id>` (`state_dir`) anchored at the trusted `data_dir`:
/// the `agent-hooks` root and the pane dir are each created when missing and refused when
/// they are links.
pub(crate) fn open_pane_dir(state_dir: &Path) -> io::Result<SafeDir> {
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not <data_dir>/agent-hooks/<pane_id>",
                state_dir.display()
            ),
        )
    };
    let pane = state_dir.file_name().ok_or_else(bad)?;
    let root_dir = state_dir.parent().ok_or_else(bad)?;
    let root = root_dir.file_name().ok_or_else(bad)?;
    let data_dir = root_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(bad)?;
    SafeDir::anchor(data_dir)?
        .open_child(root)?
        .open_child(pane)
}

pub(crate) fn refuse_link(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "refusing to follow a symlink/junction at {}",
            path.display()
        ),
    )
}

/// `name` must be exactly one normal path component (no separators, `.`, `..`, or prefix).
fn check_name(name: &OsStr) -> io::Result<()> {
    // Windows: `a:b` would address an alternate data stream of `a`.
    let stream = cfg!(windows) && name.to_string_lossy().contains(':');
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(n)), None) if n == name && !stream => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a single path component"),
        )),
    }
}

impl SafeDir {
    /// Open the trusted anchor directory, creating it when missing. The anchor itself (and
    /// anything above it) is trusted and may be reached through links.
    pub(crate) fn anchor(path: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            #[cfg(unix)]
            fd: rustix::fs::open(
                path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?,
            #[cfg(windows)]
            handle: win::open_anchor(path)?,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open (creating when missing) the real child directory `name`.
    pub(crate) fn open_child(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        self.child_dir(name.as_ref(), false)
    }

    /// Create the child directory `name`, which must not exist yet, and open it.
    pub(crate) fn create_fresh_child(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        self.child_dir(name.as_ref(), true)
    }

    #[cfg(unix)]
    fn child_dir(&self, name: &OsStr, fresh: bool) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        check_name(name)?;
        let path = self.path.join(name);
        match rustix::fs::mkdirat(&self.fd, name, Mode::RWXU | Mode::RWXG | Mode::RWXO) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) if !fresh => {}
            Err(e) => return Err(e.into()),
        }
        let fd = rustix::fs::openat(
            &self.fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| unix::refuse_or(e, &path))?;
        Ok(Self { path, fd })
    }

    #[cfg(windows)]
    fn child_dir(&self, name: &OsStr, fresh: bool) -> io::Result<Self> {
        check_name(name)?;
        let path = self.path.join(name);
        let handle = win::child_dir(&self.handle, name, fresh, &path)?;
        Ok(Self { path, handle })
    }
    /// Replace the regular file `name` with `content`. A link or directory at `name` is
    /// refused; the new file is created fresh, so a link raced in meanwhile is never followed.
    pub(crate) fn replace_file(&self, name: &str, content: &[u8]) -> io::Result<PathBuf> {
        check_name(name.as_ref())?;
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType};
            match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                    FileType::Symlink | FileType::Directory => {
                        return Err(refuse_link(&self.path.join(name)));
                    }
                    _ => rustix::fs::unlinkat(&self.fd, name, AtFlags::empty())?,
                },
                Err(rustix::io::Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(windows)]
        match win::open_entry(&self.handle, name.as_ref(), 0) {
            Ok((entry, attrs)) => {
                if win::is_link_or_dir(attrs) {
                    return Err(refuse_link(&self.path.join(name)));
                }
                win::delete(&entry)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.write_new_file(name, content)
    }

    /// Create the file `name`, which must not exist yet, with `content`.
    pub(crate) fn write_new_file(&self, name: &str, content: &[u8]) -> io::Result<PathBuf> {
        use std::io::Write as _;
        check_name(name.as_ref())?;
        let path = self.path.join(name);
        #[cfg(unix)]
        let mut file = {
            use rustix::fs::{Mode, OFlags};
            std::fs::File::from(
                rustix::fs::openat(
                    &self.fd,
                    name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
                )
                .map_err(|e| unix::refuse_or(e, &path))?,
            )
        };
        #[cfg(windows)]
        let mut file = std::fs::File::from(win::create_file(&self.handle, name.as_ref())?);
        file.write_all(content)?;
        Ok(path)
    }

    /// Remove the entry `name` (a file, or a directory tree) if present. A link at `name` is
    /// refused; links inside the tree are removed themselves, never followed.
    pub(crate) fn remove_entry(&self, name: &str) -> io::Result<()> {
        check_name(name.as_ref())?;
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType};
            match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                    FileType::Symlink => Err(refuse_link(&self.path.join(name))),
                    FileType::Directory => {
                        unix::remove_tree_at(std::os::fd::AsFd::as_fd(&self.fd), name.as_ref())
                    }
                    _ => Ok(rustix::fs::unlinkat(&self.fd, name, AtFlags::empty())?),
                },
                Err(rustix::io::Errno::NOENT) => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
        #[cfg(windows)]
        match win::open_entry(&self.handle, name.as_ref(), win::DIR_ACCESS) {
            Ok((_, attrs)) if win::is_reparse(attrs) => Err(refuse_link(&self.path.join(name))),
            Ok((entry, attrs)) => win::remove_opened(&entry, attrs),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(unix)]
mod unix {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// `O_NOFOLLOW` on a link fails with `ELOOP` (`EMLINK` on some BSDs); `O_DIRECTORY` on a
    /// non-directory with `ENOTDIR`.
    pub(super) fn refuse_or(e: rustix::io::Errno, path: &Path) -> std::io::Error {
        use rustix::io::Errno;
        if e == Errno::LOOP || e == Errno::MLINK || e == Errno::NOTDIR {
            super::refuse_link(path)
        } else {
            e.into()
        }
    }

    pub(super) fn remove_tree_at(parent: BorrowedFd<'_>, name: &OsStr) -> std::io::Result<()> {
        let dir = rustix::fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut children = Vec::new();
        for entry in rustix::fs::Dir::read_from(&dir)? {
            let entry = entry?;
            let child = entry.file_name();
            if child == c"." || child == c".." {
                continue;
            }
            let child = OsStr::from_bytes(child.to_bytes()).to_os_string();
            let is_dir = match entry.file_type() {
                FileType::Directory => true,
                FileType::Unknown => {
                    let st = rustix::fs::statat(&dir, &child, AtFlags::SYMLINK_NOFOLLOW)?;
                    FileType::from_raw_mode(st.st_mode) == FileType::Directory
                }
                _ => false,
            };
            children.push((child, is_dir));
        }
        for (child, is_dir) in children {
            if is_dir {
                remove_tree_at(dir.as_fd(), &child)?;
            } else {
                rustix::fs::unlinkat(&dir, &child, AtFlags::empty())?;
            }
        }
        rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
        FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_DIRECTORY, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
        UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FULL_DIR_INFO, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo,
        FileDispositionInfoEx, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    pub(super) const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE;
    /// Shared for read/write but not delete: while held, neither the directory nor any
    /// ancestor can be renamed, deleted, or replaced.
    const DIR_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

    /// The trusted anchor, opened by path (links above and at the anchor are trusted).
    pub(super) fn open_anchor(path: &Path) -> io::Result<OwnedHandle> {
        use std::os::windows::fs::OpenOptionsExt;
        Ok(std::fs::OpenOptions::new()
            .read(true)
            .share_mode(DIR_SHARE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
            .into())
    }

    /// `NtCreateFile` of the single component `name` relative to the open directory `parent`,
    /// never following a reparse point at `name`.
    fn nt_open(
        parent: &OwnedHandle,
        name: &OsStr,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
    ) -> io::Result<OwnedHandle> {
        let wide: Vec<u16> = name.encode_wide().collect();
        let bytes = u16::try_from(wide.len() * 2)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle() as HANDLE,
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: every pointer refers to a live local for the duration of the call.
        let status = unsafe {
            let mut io_status: IO_STATUS_BLOCK = std::mem::zeroed();
            NtCreateFile(
                &mut handle,
                access
                    | FILE_READ_ATTRIBUTES
                    | windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE,
                &attributes,
                &mut io_status,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                share,
                disposition,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            // SAFETY: pure status-code translation.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        // SAFETY: `NtCreateFile` succeeded, so `handle` is a fresh handle we own.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as _) })
    }

    fn attributes(handle: &OwnedHandle) -> io::Result<u32> {
        // SAFETY: `info` is a valid out-pointer and `handle` is open.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(handle.as_raw_handle() as HANDLE, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info.dwFileAttributes)
        }
    }

    pub(super) fn is_reparse(attrs: u32) -> bool {
        attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(super) fn is_link_or_dir(attrs: u32) -> bool {
        is_reparse(attrs) || attrs & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    /// Open (creating when missing, or only creating when `fresh`) the real directory `name`
    /// under `parent`; a link, reparse point, or non-directory there is refused.
    pub(super) fn child_dir(
        parent: &OwnedHandle,
        name: &OsStr,
        fresh: bool,
        path: &Path,
    ) -> io::Result<OwnedHandle> {
        let disposition = if fresh { FILE_CREATE } else { FILE_OPEN_IF };
        let handle = nt_open(
            parent,
            name,
            DIR_ACCESS,
            DIR_SHARE,
            disposition,
            FILE_DIRECTORY_FILE,
        )
        .map_err(|e| {
            if e.raw_os_error() == Some(ERROR_DIRECTORY as i32) {
                super::refuse_link(path)
            } else {
                e
            }
        })?;
        let attrs = attributes(&handle)?;
        if is_reparse(attrs) || attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(super::refuse_link(path));
        }
        Ok(handle)
    }

    /// Create the regular file `name` under `parent`; fails if anything already exists there.
    pub(super) fn create_file(parent: &OwnedHandle, name: &OsStr) -> io::Result<OwnedHandle> {
        nt_open(
            parent,
            name,
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )
    }

    /// Open the entry `name` under `parent` itself (a link is opened, not followed) for
    /// deletion, returning it with its attributes.
    pub(super) fn open_entry(
        parent: &OwnedHandle,
        name: &OsStr,
        access: u32,
    ) -> io::Result<(OwnedHandle, u32)> {
        let handle = nt_open(
            parent,
            name,
            access | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            0,
        )?;
        let attrs = attributes(&handle)?;
        Ok((handle, attrs))
    }

    /// Mark the opened entry deleted: POSIX semantics (name gone immediately) when the file
    /// system supports it, classic delete-on-close otherwise.
    pub(super) fn delete(handle: &OwnedHandle) -> io::Result<()> {
        let raw = handle.as_raw_handle() as HANDLE;
        let ex = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        // SAFETY: the info structs are live locals of the declared size.
        unsafe {
            if SetFileInformationByHandle(
                raw,
                FileDispositionInfoEx,
                (&ex as *const FILE_DISPOSITION_INFO_EX).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            ) != 0
            {
                return Ok(());
            }
            let classic = FILE_DISPOSITION_INFO { DeleteFile: true };
            if SetFileInformationByHandle(
                raw,
                FileDispositionInfo,
                (&classic as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Delete an opened entry; a real directory is emptied first, one name at a time relative
    /// to its own handle. Links inside are deleted themselves, never followed.
    pub(super) fn remove_opened(handle: &OwnedHandle, attrs: u32) -> io::Result<()> {
        if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 && !is_reparse(attrs) {
            for child in list_dir(handle)? {
                let (entry, child_attrs) = open_entry(handle, &child, DIR_ACCESS)?;
                remove_opened(&entry, child_attrs)?;
            }
        }
        delete(handle)
    }

    fn list_dir(handle: &OwnedHandle) -> io::Result<Vec<std::ffi::OsString>> {
        use std::os::windows::ffi::OsStringExt;
        let raw = handle.as_raw_handle() as HANDLE;
        let mut buf = vec![0u64; 8 * 1024];
        let mut names = Vec::new();
        let mut class = FileFullDirectoryRestartInfo;
        loop {
            // SAFETY: `buf` is a live, 8-byte aligned buffer of the stated size.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    raw,
                    class,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 8) as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(names);
                }
                return Err(e);
            }
            class = FileFullDirectoryInfo;
            let mut offset = 0usize;
            loop {
                // SAFETY: the kernel filled `buf` with a chain of `FILE_FULL_DIR_INFO`
                // records; `offset` follows their `NextEntryOffset` links.
                let (next, name) = unsafe {
                    let info = buf
                        .as_ptr()
                        .cast::<u8>()
                        .add(offset)
                        .cast::<FILE_FULL_DIR_INFO>();
                    let len = (*info).FileNameLength as usize / 2;
                    let name = std::slice::from_raw_parts(
                        std::ptr::addr_of!((*info).FileName).cast::<u16>(),
                        len,
                    );
                    (
                        (*info).NextEntryOffset as usize,
                        std::ffi::OsString::from_wide(name),
                    )
                };
                if name != "." && name != ".." {
                    names.push(name);
                }
                if next == 0 {
                    break;
                }
                offset += next;
            }
        }
    }
}
