//! Safe read-only workspace file tree and text reading for Clowder Daemon (ADR-0022).
//!
//! Security invariants:
//! - Linux-only fail-closed (`#[cfg(not(target_os = "linux"))]` returns `unsupported_platform`).
//! - Each configured `allowed_directories` root is pinned once to an `OwnedFd` + `(st_dev, st_ino)`
//!   by walking `/` component-by-component with `O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
//! - Every workspace root is verified against the pinned allow-root's live `(st_dev, st_ino)` and
//!   opened strictly relative to that pinned allow-root FD (`openat`), closing ancestor directory
//!   replacement TOCTOU windows (both symlink and non-symlink directory swaps).
//! - Every opened file is verified via `fstat` on that exact FD (`S_ISREG`) and read from
//!   that same FD; FIFOs, sockets, devices, directories and symlinks are rejected without blocking.
//! - Concurrency permits (per-session 4, global 16) are moved into the blocking worker closure and
//!   stay held until the worker actually exits; timeout signals cooperative cancellation and ends
//!   waiting promptly without releasing active worker slots early.
//! - `.git` path components are rejected on direct requests and hidden during tree walks.
//! - Non-UTF-8 filenames and file contents are reported with stable `invalid_utf8` states
//!   and are never lossily decoded.
//! - Never launches or interacts with any Agent adapter or subprocess.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_protocol::{
    FILE_ACTION_READ, FILE_ACTION_TREE, FILE_MAX_CONCURRENT_GLOBAL,
    FILE_MAX_CONCURRENT_PER_SESSION, FILE_READ_MAX_BYTES, FILE_REQUEST_TIMEOUT_SECS,
    FILE_REQUEST_TYPE, FILE_RESPONSE_MAX_BYTES, FILE_RESPONSE_TYPE, FILE_TREE_MAX_DEPTH,
    FILE_TREE_MAX_NODES, FileContentKind, FileRequest, FileResponse, FileTreeNode,
    FileTreeNodeKind, is_valid_chat_request_id, is_valid_instance_id, validate_relative_file_path,
};
use sha2::{Digest, Sha256};

use crate::chat::ChatService;
use crate::targets::{InstanceDef, current_system_account};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpError {
    InvalidDirectory,
    FileNotFound,
    SymlinkNotAllowed,
    NonRegularFile,
    NotADirectory,
    PermissionDenied,
    Unreadable,
    Cancelled,
    UnsupportedPlatform,
}

impl FileOpError {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::InvalidDirectory => "invalid_directory",
            Self::FileNotFound => "file_not_found",
            Self::SymlinkNotAllowed => "symlink_not_allowed",
            Self::NonRegularFile => "non_regular_file",
            Self::NotADirectory => "not_a_directory",
            Self::PermissionDenied => "permission_denied",
            Self::Unreadable => "unreadable",
            Self::Cancelled => "timeout",
            Self::UnsupportedPlatform => "unsupported_platform",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFileOutcome {
    Text {
        content: String,
        size_bytes: u64,
        complete: bool,
        truncated: bool,
        digest: Option<String>,
    },
    Binary {
        size_bytes: u64,
        truncated: bool,
    },
    InvalidUtf8 {
        size_bytes: u64,
        truncated: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeOutcome {
    pub nodes: Vec<FileTreeNode>,
    pub complete: bool,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Classify raw bytes read from a verified regular-file FD.
/// All outcomes report `size_bytes = st_size` from `fstat` on that exact FD so
/// size semantics stay uniform across complete text, truncated text, binary,
/// and invalid UTF-8 results.
fn classify_file_bytes(buf: &[u8], st_size: u64, max_read_bytes: usize) -> ReadFileOutcome {
    let was_truncated = buf.len() > max_read_bytes;
    let slice = if was_truncated {
        &buf[..max_read_bytes]
    } else {
        buf
    };
    if slice.contains(&0) {
        return ReadFileOutcome::Binary {
            size_bytes: st_size,
            truncated: was_truncated,
        };
    }
    match std::str::from_utf8(slice) {
        Ok(text) => {
            if was_truncated {
                ReadFileOutcome::Text {
                    content: text.to_owned(),
                    size_bytes: st_size,
                    complete: false,
                    truncated: true,
                    digest: None,
                }
            } else {
                ReadFileOutcome::Text {
                    content: text.to_owned(),
                    size_bytes: st_size,
                    complete: true,
                    truncated: false,
                    digest: Some(sha256_hex(slice)),
                }
            }
        }
        Err(err) => {
            if was_truncated && err.error_len().is_none() {
                // Only truncated mid-codepoint at our hard byte cap; the prefix
                // before the split codepoint is valid UTF-8.
                let prefix = std::str::from_utf8(&slice[..err.valid_up_to()])
                    .expect("valid_up_to prefix must be valid UTF-8")
                    .to_owned();
                ReadFileOutcome::Text {
                    content: prefix,
                    size_bytes: st_size,
                    complete: false,
                    truncated: true,
                    digest: None,
                }
            } else {
                // Genuine invalid UTF-8 bytes: never use lossy decoding.
                ReadFileOutcome::InvalidUtf8 {
                    size_bytes: st_size,
                    truncated: was_truncated,
                }
            }
        }
    }
}

/// Pinned allow-root directory handle holding an already-opened directory FD
/// and its immutable `(st_dev, st_ino)` identity on Linux.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct PinnedAllowedRoot {
    canonical_path: PathBuf,
    fd: Arc<std::os::fd::OwnedFd>,
    dev: u64,
    ino: u64,
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone)]
pub struct PinnedAllowedRoot {
    _private: (),
}

impl PinnedAllowedRoot {
    /// Pin an absolute configured `allowed_directories` path to a real directory
    /// FD by walking `/` component-by-component with `O_NOFOLLOW | O_DIRECTORY`.
    pub fn open(path: &Path) -> Result<Self, FileOpError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Err(FileOpError::UnsupportedPlatform)
        }
        #[cfg(target_os = "linux")]
        {
            linux_fd::pin_allowed_root(path)
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.fd.as_fd()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn dev(&self) -> u64 {
        self.dev
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn verify_unchanged(&self) -> Result<(), FileOpError> {
        linux_fd::verify_pinned_root_unchanged_pub(self)
    }
}

#[cfg(target_os = "linux")]
mod linux_fd {
    use super::*;
    use std::ffi::{CStr, CString, OsStr};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    use std::ptr::NonNull;

    const OPEN_FLAGS_FILE: libc::c_int =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    const OPEN_FLAGS_DIR: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

    struct SafeDir(NonNull<libc::DIR>);

    impl SafeDir {
        fn from_fd(fd: OwnedFd) -> Result<Self, FileOpError> {
            let raw = fd.into_raw_fd();
            // SAFETY: `fdopendir` takes ownership of `raw` only when it returns non-null.
            let ptr = unsafe { libc::fdopendir(raw) };
            match NonNull::new(ptr) {
                Some(dir) => Ok(Self(dir)),
                None => {
                    let err = std::io::Error::last_os_error();
                    // SAFETY: `fdopendir` failed, so we still own `raw`.
                    unsafe {
                        let _ = OwnedFd::from_raw_fd(raw);
                    }
                    Err(map_errno(err.raw_os_error().unwrap_or(0), false))
                }
            }
        }

        fn dir_fd(&self) -> BorrowedFd<'_> {
            // SAFETY: `self.0` is a valid open `DIR*` for the lifetime of `&self`.
            let raw = unsafe { libc::dirfd(self.0.as_ptr()) };
            debug_assert!(raw >= 0);
            // SAFETY: `dirfd` returns the underlying descriptor owned by `self.0`.
            unsafe { BorrowedFd::borrow_raw(raw) }
        }

        fn read_entry_names(
            &mut self,
            cancelled: &AtomicBool,
        ) -> Result<Vec<Vec<u8>>, FileOpError> {
            let mut entries = Vec::new();
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err(FileOpError::Cancelled);
                }
                // SAFETY: Reset `errno` before `readdir` so EOF (`errno == 0`) is
                // distinguishable from a real I/O failure.
                unsafe {
                    *libc::__errno_location() = 0;
                }
                let ent = unsafe { libc::readdir(self.0.as_ptr()) };
                if ent.is_null() {
                    let err = unsafe { *libc::__errno_location() };
                    if err != 0 {
                        return Err(map_errno(err, false));
                    }
                    break;
                }
                // SAFETY: `ent` is non-null and `d_name` is NUL-terminated.
                let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
                if name == b"." || name == b".." || name == b".git" {
                    continue;
                }
                entries.push(name.to_vec());
            }
            entries.sort();
            Ok(entries)
        }
    }

    impl Drop for SafeDir {
        fn drop(&mut self) {
            // SAFETY: `self.0` is uniquely owned and closed exactly once here.
            unsafe {
                libc::closedir(self.0.as_ptr());
            }
        }
    }

    fn map_errno(errno: libc::c_int, expecting_dir: bool) -> FileOpError {
        match errno {
            libc::ELOOP => FileOpError::SymlinkNotAllowed,
            libc::ENOENT => FileOpError::FileNotFound,
            libc::ENOTDIR => {
                if expecting_dir {
                    FileOpError::NotADirectory
                } else {
                    FileOpError::NonRegularFile
                }
            }
            libc::EISDIR | libc::ENXIO => FileOpError::NonRegularFile,
            libc::EACCES | libc::EPERM => FileOpError::PermissionDenied,
            _ => FileOpError::Unreadable,
        }
    }

    fn fstat_fd(fd: BorrowedFd<'_>) -> Result<libc::stat, FileOpError> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err, false));
        }
        Ok(st)
    }

    fn fstatat_nofollow(dir_fd: BorrowedFd<'_>, name: &CStr) -> Result<libc::stat, FileOpError> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err, false));
        }
        Ok(st)
    }

    fn dup_cloexec(fd: BorrowedFd<'_>) -> Result<OwnedFd, FileOpError> {
        let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err, true));
        }
        // SAFETY: `raw` is a newly created valid FD owned exclusively by us.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn openat_dir(parent: BorrowedFd<'_>, name: &CStr) -> Result<OwnedFd, FileOpError> {
        let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_DIR) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err, true));
        }
        // SAFETY: `raw` is a newly opened valid FD.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(FileOpError::NotADirectory);
        }
        Ok(fd)
    }

    fn openat_regular_file(
        parent: BorrowedFd<'_>,
        name: &CStr,
    ) -> Result<(OwnedFd, libc::stat), FileOpError> {
        // Pre-check via fstatat(AT_SYMLINK_NOFOLLOW) so non-regular files (devices,
        // sockets, FIFOs, directories) and symlinks are rejected before open().
        let pre = fstatat_nofollow(parent, name)?;
        match pre.st_mode & libc::S_IFMT {
            libc::S_IFLNK => return Err(FileOpError::SymlinkNotAllowed),
            libc::S_IFREG => {}
            _ => return Err(FileOpError::NonRegularFile),
        }

        // Actual descriptor-relative open with O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC.
        let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_FILE) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err, false));
        }
        // SAFETY: `raw` is a newly opened valid FD.
        let file_fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // Immediately fstat the exact opened FD to close any race between fstatat and openat.
        let st = fstat_fd(file_fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(FileOpError::NonRegularFile);
        }
        Ok((file_fd, st))
    }

    /// Walk an absolute path from `/` without following any symlink components,
    /// returning the opened directory FD and its `fstat` metadata.
    fn open_absolute_dir_nofollow(
        path: &Path,
    ) -> Result<(OwnedFd, libc::stat, PathBuf), FileOpError> {
        if !path.is_absolute() {
            return Err(FileOpError::InvalidDirectory);
        }
        let slash = CString::new("/").expect("static slash has no NUL");
        let raw_root = unsafe { libc::open(slash.as_ptr(), OPEN_FLAGS_DIR) };
        if raw_root < 0 {
            return Err(FileOpError::InvalidDirectory);
        }
        // SAFETY: `raw_root` is a newly opened valid FD for `/`.
        let mut current = unsafe { OwnedFd::from_raw_fd(raw_root) };
        let mut normalized = PathBuf::from("/");
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(part) => {
                    let c_part =
                        CString::new(part.as_bytes()).map_err(|_| FileOpError::InvalidDirectory)?;
                    match fstatat_nofollow(current.as_fd(), &c_part) {
                        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                            return Err(FileOpError::SymlinkNotAllowed);
                        }
                        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {}
                        Ok(_) => return Err(FileOpError::InvalidDirectory),
                        Err(FileOpError::PermissionDenied) => {
                            return Err(FileOpError::PermissionDenied);
                        }
                        Err(_) => return Err(FileOpError::InvalidDirectory),
                    }
                    current = match openat_dir(current.as_fd(), &c_part) {
                        Ok(fd) => fd,
                        Err(FileOpError::SymlinkNotAllowed) => {
                            return Err(FileOpError::SymlinkNotAllowed);
                        }
                        Err(FileOpError::PermissionDenied) => {
                            return Err(FileOpError::PermissionDenied);
                        }
                        Err(_) => return Err(FileOpError::InvalidDirectory),
                    };
                    normalized.push(part);
                }
                _ => return Err(FileOpError::InvalidDirectory),
            }
        }
        let st = fstat_fd(current.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(FileOpError::InvalidDirectory);
        }
        Ok((current, st, normalized))
    }

    pub fn pin_allowed_root(path: &Path) -> Result<PinnedAllowedRoot, FileOpError> {
        let (fd, st, normalized) = open_absolute_dir_nofollow(path)?;
        Ok(PinnedAllowedRoot {
            canonical_path: normalized,
            fd: Arc::new(fd),
            dev: st.st_dev,
            ino: st.st_ino,
        })
    }

    pub(super) fn verify_pinned_root_unchanged_pub(
        pinned: &PinnedAllowedRoot,
    ) -> Result<(), FileOpError> {
        verify_pinned_root_unchanged(pinned)
    }

    fn verify_pinned_root_unchanged(pinned: &PinnedAllowedRoot) -> Result<(), FileOpError> {
        let (_live_fd, live_st, _) = open_absolute_dir_nofollow(&pinned.canonical_path)?;
        if live_st.st_dev != pinned.dev || live_st.st_ino != pinned.ino {
            return Err(FileOpError::InvalidDirectory);
        }
        Ok(())
    }

    fn open_sub_dir_os(
        base_fd: BorrowedFd<'_>,
        components: &[&OsStr],
        cancelled: &AtomicBool,
    ) -> Result<OwnedFd, FileOpError> {
        let mut current = dup_cloexec(base_fd)?;
        for component in components {
            if cancelled.load(Ordering::Acquire) {
                return Err(FileOpError::Cancelled);
            }
            let c_name = CString::new(component.as_bytes()).map_err(|_| FileOpError::Unreadable)?;
            let pre = fstatat_nofollow(current.as_fd(), &c_name)?;
            match pre.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(FileOpError::SymlinkNotAllowed),
                libc::S_IFDIR => {}
                _ => return Err(FileOpError::NotADirectory),
            }
            current = openat_dir(current.as_fd(), &c_name)?;
        }
        Ok(current)
    }

    /// Open the bound workspace root strictly relative to one of the already-pinned
    /// allow-root FDs. First confirms the allow-root path on disk still maps to the
    /// exact pinned `(st_dev, st_ino)` (rejecting non-symlink ancestor swaps), then
    /// walks the workspace relative suffix exclusively from `pinned.fd` so no race
    /// can ever enter a swapped-in rogue directory.
    pub fn open_workspace_under_pinned_roots(
        canonical_root: &Path,
        pinned_roots: &[PinnedAllowedRoot],
        cancelled: &AtomicBool,
    ) -> Result<OwnedFd, FileOpError> {
        if !canonical_root.is_absolute() || pinned_roots.is_empty() {
            return Err(FileOpError::InvalidDirectory);
        }
        for pinned in pinned_roots {
            let Ok(suffix) = canonical_root.strip_prefix(&pinned.canonical_path) else {
                continue;
            };
            let mut rel_parts: Vec<&OsStr> = Vec::new();
            let mut valid_suffix = true;
            for component in suffix.components() {
                match component {
                    Component::Normal(part) => rel_parts.push(part),
                    _ => {
                        valid_suffix = false;
                        break;
                    }
                }
            }
            if !valid_suffix {
                return Err(FileOpError::InvalidDirectory);
            }
            // Reject if the configured allow-root directory itself was swapped on disk.
            verify_pinned_root_unchanged(pinned)?;
            // Walk workspace components strictly beneath the pinned allow-root FD.
            return match open_sub_dir_os(pinned.fd.as_fd(), &rel_parts, cancelled) {
                Ok(fd) => Ok(fd),
                Err(FileOpError::SymlinkNotAllowed) => Err(FileOpError::SymlinkNotAllowed),
                Err(FileOpError::PermissionDenied) => Err(FileOpError::PermissionDenied),
                Err(FileOpError::Cancelled) => Err(FileOpError::Cancelled),
                Err(_) => Err(FileOpError::InvalidDirectory),
            };
        }
        Err(FileOpError::InvalidDirectory)
    }

    fn open_sub_dir(
        root_fd: BorrowedFd<'_>,
        components: &[&str],
        cancelled: &AtomicBool,
    ) -> Result<OwnedFd, FileOpError> {
        let os_parts: Vec<&OsStr> = components.iter().map(|s| OsStr::new(*s)).collect();
        open_sub_dir_os(root_fd, &os_parts, cancelled)
    }

    pub fn read_file_from_root(
        root_fd: BorrowedFd<'_>,
        components: &[&str],
        max_read_bytes: usize,
        cancelled: &AtomicBool,
    ) -> Result<ReadFileOutcome, FileOpError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(FileOpError::Cancelled);
        }
        let Some((leaf, parents)) = components.split_last() else {
            return Err(FileOpError::NonRegularFile);
        };
        let parent_fd = open_sub_dir(root_fd, parents, cancelled)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(FileOpError::Cancelled);
        }
        let c_leaf = CString::new(*leaf).map_err(|_| FileOpError::Unreadable)?;
        let (file_fd, st) = openat_regular_file(parent_fd.as_fd(), &c_leaf)?;
        let st_size = u64::try_from(st.st_size).unwrap_or(0);

        // Read strictly from this exact opened FD up to `max_read_bytes + 1` bytes.
        let target_cap = max_read_bytes.saturating_add(1);
        let mut buf = Vec::with_capacity(usize::min(
            target_cap,
            usize::try_from(st_size)
                .unwrap_or(target_cap)
                .min(64 * 1024),
        ));
        let mut chunk = [0u8; 16 * 1024];
        while buf.len() < target_cap {
            if cancelled.load(Ordering::Acquire) {
                return Err(FileOpError::Cancelled);
            }
            let remaining = target_cap - buf.len();
            let to_read = remaining.min(chunk.len());
            let n = unsafe {
                libc::read(
                    file_fd.as_raw_fd(),
                    chunk.as_mut_ptr().cast::<libc::c_void>(),
                    to_read,
                )
            };
            if n == 0 {
                break;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                return Err(map_errno(err, false));
            }
            buf.extend_from_slice(&chunk[..n as usize]);
        }

        Ok(classify_file_bytes(&buf, st_size, max_read_bytes))
    }

    fn dir_has_visible_entries(
        dir_fd: OwnedFd,
        cancelled: &AtomicBool,
    ) -> Result<bool, FileOpError> {
        let dir = SafeDir::from_fd(dir_fd)?;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(FileOpError::Cancelled);
            }
            unsafe {
                *libc::__errno_location() = 0;
            }
            let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
            if ent.is_null() {
                let err = unsafe { *libc::__errno_location() };
                if err != 0 {
                    return Err(map_errno(err, true));
                }
                return Ok(false);
            }
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
            if name == b"." || name == b".." || name == b".git" {
                continue;
            }
            return Ok(true);
        }
    }

    fn node_error_code(err: FileOpError) -> &'static str {
        match err {
            FileOpError::PermissionDenied => "permission_denied",
            _ => "unreadable",
        }
    }

    struct WalkState {
        nodes: Vec<FileTreeNode>,
        max_depth: usize,
        max_nodes: usize,
        hit_max_nodes: bool,
        hit_max_depth: bool,
        has_unreadable_subtree: bool,
    }

    fn walk_dir(
        dir_fd: OwnedFd,
        cur_rel: &str,
        depth: usize,
        state: &mut WalkState,
        cancelled: &AtomicBool,
    ) -> Result<(), FileOpError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(FileOpError::Cancelled);
        }
        let mut safe_dir = SafeDir::from_fd(dir_fd)?;
        let entries = safe_dir.read_entry_names(cancelled)?;
        for raw_name in entries {
            if cancelled.load(Ordering::Acquire) {
                return Err(FileOpError::Cancelled);
            }
            let Ok(c_name) = CString::new(raw_name.clone()) else {
                continue;
            };
            let Ok(name) = std::str::from_utf8(&raw_name) else {
                if state.nodes.len() >= state.max_nodes {
                    state.hit_max_nodes = true;
                    return Ok(());
                }
                state.nodes.push(FileTreeNode {
                    path: None,
                    parent_path: cur_rel.to_owned(),
                    name: None,
                    kind: FileTreeNodeKind::InvalidUtf8,
                    depth,
                    size_bytes: None,
                    readable: false,
                    truncated: false,
                    error: Some("invalid_utf8".to_owned()),
                });
                continue;
            };
            if name.contains('/') || name.contains('\\') || name.chars().any(char::is_control) {
                continue;
            }
            // Only ignore explicit concurrent deletion (`FileNotFound`); propagate
            // permission/I/O errors (e.g., `EACCES` on non-searchable `0444` dir)
            // so incomplete subtrees are never silently dropped or marked complete.
            let st = match fstatat_nofollow(safe_dir.dir_fd(), &c_name) {
                Ok(st) => st,
                Err(FileOpError::FileNotFound) => continue,
                Err(err) => return Err(err),
            };
            let child_rel = if cur_rel.is_empty() {
                name.to_owned()
            } else {
                format!("{cur_rel}/{name}")
            };
            match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => {
                    if state.nodes.len() >= state.max_nodes {
                        state.hit_max_nodes = true;
                        return Ok(());
                    }
                    // Verify real read accessibility with O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC
                    // so unreadable regular files (e.g. mode 000) report `readable: false` + stable error.
                    match openat_regular_file(safe_dir.dir_fd(), &c_name) {
                        Ok((_file_fd, open_st)) => {
                            state.nodes.push(FileTreeNode {
                                path: Some(child_rel),
                                parent_path: cur_rel.to_owned(),
                                name: Some(name.to_owned()),
                                kind: FileTreeNodeKind::File,
                                depth,
                                size_bytes: Some(u64::try_from(open_st.st_size).unwrap_or(0)),
                                readable: true,
                                truncated: false,
                                error: None,
                            });
                        }
                        Err(
                            FileOpError::SymlinkNotAllowed
                            | FileOpError::FileNotFound
                            | FileOpError::NonRegularFile,
                        ) => {
                            // Concurrent swap to symlink/special file or deletion: never expose.
                            continue;
                        }
                        Err(err) => {
                            state.nodes.push(FileTreeNode {
                                path: Some(child_rel),
                                parent_path: cur_rel.to_owned(),
                                name: Some(name.to_owned()),
                                kind: FileTreeNodeKind::File,
                                depth,
                                size_bytes: Some(u64::try_from(st.st_size).unwrap_or(0)),
                                readable: false,
                                truncated: false,
                                error: Some(node_error_code(err).to_owned()),
                            });
                        }
                    }
                }
                libc::S_IFDIR => {
                    if state.nodes.len() >= state.max_nodes {
                        state.hit_max_nodes = true;
                        return Ok(());
                    }
                    if depth < state.max_depth {
                        match openat_dir(safe_dir.dir_fd(), &c_name) {
                            Ok(child_fd) => {
                                let dir_idx = state.nodes.len();
                                state.nodes.push(FileTreeNode {
                                    path: Some(child_rel.clone()),
                                    parent_path: cur_rel.to_owned(),
                                    name: Some(name.to_owned()),
                                    kind: FileTreeNodeKind::Directory,
                                    depth,
                                    size_bytes: None,
                                    readable: true,
                                    truncated: false,
                                    error: None,
                                });
                                match walk_dir(child_fd, &child_rel, depth + 1, state, cancelled) {
                                    Ok(()) => {}
                                    Err(FileOpError::Cancelled) => {
                                        return Err(FileOpError::Cancelled);
                                    }
                                    Err(err) => {
                                        // Child directory enumeration or fstatat failed (e.g. `0444` dir
                                        // without execute bit): drop partial descendants, mark this
                                        // directory unreadable, and mark the tree incomplete.
                                        state.nodes.truncate(dir_idx + 1);
                                        state.nodes[dir_idx].readable = false;
                                        state.nodes[dir_idx].error =
                                            Some(node_error_code(err).to_owned());
                                        state.has_unreadable_subtree = true;
                                    }
                                }
                                if state.hit_max_nodes {
                                    return Ok(());
                                }
                            }
                            Err(
                                FileOpError::SymlinkNotAllowed
                                | FileOpError::NotADirectory
                                | FileOpError::FileNotFound,
                            ) => {
                                // Concurrent swap to symlink/file or deletion: never follow.
                                continue;
                            }
                            Err(err) => {
                                state.has_unreadable_subtree = true;
                                state.nodes.push(FileTreeNode {
                                    path: Some(child_rel),
                                    parent_path: cur_rel.to_owned(),
                                    name: Some(name.to_owned()),
                                    kind: FileTreeNodeKind::Directory,
                                    depth,
                                    size_bytes: None,
                                    readable: false,
                                    truncated: false,
                                    error: Some(node_error_code(err).to_owned()),
                                });
                            }
                        }
                    } else {
                        match openat_dir(safe_dir.dir_fd(), &c_name) {
                            Ok(child_fd) => match dir_has_visible_entries(child_fd, cancelled) {
                                Ok(has_more) => {
                                    if has_more {
                                        state.hit_max_depth = true;
                                    }
                                    state.nodes.push(FileTreeNode {
                                        path: Some(child_rel),
                                        parent_path: cur_rel.to_owned(),
                                        name: Some(name.to_owned()),
                                        kind: FileTreeNodeKind::Directory,
                                        depth,
                                        size_bytes: None,
                                        readable: true,
                                        truncated: has_more,
                                        error: None,
                                    });
                                }
                                Err(FileOpError::Cancelled) => {
                                    return Err(FileOpError::Cancelled);
                                }
                                Err(err) => {
                                    state.has_unreadable_subtree = true;
                                    state.nodes.push(FileTreeNode {
                                        path: Some(child_rel),
                                        parent_path: cur_rel.to_owned(),
                                        name: Some(name.to_owned()),
                                        kind: FileTreeNodeKind::Directory,
                                        depth,
                                        size_bytes: None,
                                        readable: false,
                                        truncated: false,
                                        error: Some(node_error_code(err).to_owned()),
                                    });
                                }
                            },
                            Err(
                                FileOpError::SymlinkNotAllowed
                                | FileOpError::NotADirectory
                                | FileOpError::FileNotFound,
                            ) => {
                                continue;
                            }
                            Err(err) => {
                                state.has_unreadable_subtree = true;
                                state.nodes.push(FileTreeNode {
                                    path: Some(child_rel),
                                    parent_path: cur_rel.to_owned(),
                                    name: Some(name.to_owned()),
                                    kind: FileTreeNodeKind::Directory,
                                    depth,
                                    size_bytes: None,
                                    readable: false,
                                    truncated: false,
                                    error: Some(node_error_code(err).to_owned()),
                                });
                            }
                        }
                    }
                }
                // Symlinks, FIFOs, sockets, devices are never followed or exposed as readable nodes.
                _ => {}
            }
        }
        Ok(())
    }

    pub fn list_tree_from_root(
        root_fd: BorrowedFd<'_>,
        start_path: &str,
        start_components: &[&str],
        max_depth: usize,
        max_nodes: usize,
        cancelled: &AtomicBool,
    ) -> Result<TreeOutcome, FileOpError> {
        let start_fd = if start_components.is_empty() {
            // A dup can share the pinned allow-root's directory offset across requests.
            // Open "." relative to the verified FD for an independent directory stream.
            openat_dir(root_fd, c".")?
        } else {
            open_sub_dir(root_fd, start_components, cancelled)?
        };
        let mut state = WalkState {
            nodes: Vec::new(),
            max_depth,
            max_nodes,
            hit_max_nodes: false,
            hit_max_depth: false,
            has_unreadable_subtree: false,
        };
        walk_dir(start_fd, start_path, 1, &mut state, cancelled)?;
        let (truncated, truncation_reason) = if state.hit_max_nodes {
            (true, Some("max_nodes".to_owned()))
        } else if state.hit_max_depth {
            (true, Some("max_depth".to_owned()))
        } else {
            (false, None)
        };
        Ok(TreeOutcome {
            nodes: state.nodes,
            complete: !truncated && !state.has_unreadable_subtree,
            truncated,
            truncation_reason,
        })
    }
}

/// Safe read primitive operating directly against already-pinned allow-root FDs.
pub fn safe_read_file_pinned(
    canonical_root: &Path,
    pinned_roots: &[PinnedAllowedRoot],
    relative_path: &str,
    max_read_bytes: usize,
    cancelled: &AtomicBool,
) -> Result<ReadFileOutcome, FileOpError> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            canonical_root,
            pinned_roots,
            relative_path,
            max_read_bytes,
            cancelled,
        );
        Err(FileOpError::UnsupportedPlatform)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let components = validate_relative_file_path(relative_path, false)
            .map_err(|_| FileOpError::Unreadable)?;
        let root_fd =
            linux_fd::open_workspace_under_pinned_roots(canonical_root, pinned_roots, cancelled)?;
        linux_fd::read_file_from_root(root_fd.as_fd(), &components, max_read_bytes, cancelled)
    }
}

/// Safe tree primitive operating directly against already-pinned allow-root FDs.
pub fn safe_list_tree_pinned(
    canonical_root: &Path,
    pinned_roots: &[PinnedAllowedRoot],
    relative_path: &str,
    max_depth: usize,
    max_nodes: usize,
    cancelled: &AtomicBool,
) -> Result<TreeOutcome, FileOpError> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            canonical_root,
            pinned_roots,
            relative_path,
            max_depth,
            max_nodes,
            cancelled,
        );
        Err(FileOpError::UnsupportedPlatform)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let components = validate_relative_file_path(relative_path, true)
            .map_err(|_| FileOpError::Unreadable)?;
        let root_fd =
            linux_fd::open_workspace_under_pinned_roots(canonical_root, pinned_roots, cancelled)?;
        linux_fd::list_tree_from_root(
            root_fd.as_fd(),
            relative_path,
            &components,
            max_depth,
            max_nodes,
            cancelled,
        )
    }
}

fn pin_allowed_directories(allowed_directories: &[PathBuf]) -> Vec<PinnedAllowedRoot> {
    allowed_directories
        .iter()
        .filter_map(|dir| PinnedAllowedRoot::open(dir).ok())
        .collect()
}

/// Low-level safe read primitive for Linux FD-pinned reads (also directly testable).
/// Pins configured `allowed_directories` as FDs first, then opens the workspace
/// strictly relative to the matching pinned allow-root FD.
pub fn safe_read_file(
    canonical_root: &Path,
    allowed_directories: &[PathBuf],
    relative_path: &str,
    max_read_bytes: usize,
) -> Result<ReadFileOutcome, FileOpError> {
    let pinned = pin_allowed_directories(allowed_directories);
    let cancelled = AtomicBool::new(false);
    safe_read_file_pinned(
        canonical_root,
        &pinned,
        relative_path,
        max_read_bytes,
        &cancelled,
    )
}

/// Low-level safe tree primitive for Linux FD-pinned directory walks.
pub fn safe_list_tree(
    canonical_root: &Path,
    allowed_directories: &[PathBuf],
    relative_path: &str,
    max_depth: usize,
    max_nodes: usize,
) -> Result<TreeOutcome, FileOpError> {
    let pinned = pin_allowed_directories(allowed_directories);
    let cancelled = AtomicBool::new(false);
    safe_list_tree_pinned(
        canonical_root,
        &pinned,
        relative_path,
        max_depth,
        max_nodes,
        &cancelled,
    )
}

#[derive(Default)]
struct ConcurrencyState {
    global_active: usize,
    per_session: HashMap<String, usize>,
}

/// Shared concurrency tracker bounding BOTH per-session and global active blocking
/// file workers. Permits are moved into the blocking closure and released only when
/// the blocking worker actually exits (never prematurely on timeout).
struct FileConcurrencyTracker {
    state: Mutex<ConcurrencyState>,
    max_per_session: usize,
    max_global: usize,
}

impl FileConcurrencyTracker {
    fn new(max_per_session: usize, max_global: usize) -> Self {
        Self {
            state: Mutex::new(ConcurrencyState::default()),
            max_per_session,
            max_global,
        }
    }

    fn try_acquire(self: &Arc<Self>, session_id: &str) -> Option<FileWorkPermit> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session_active = guard.per_session.get(session_id).copied().unwrap_or(0);
        if guard.global_active >= self.max_global || session_active >= self.max_per_session {
            return None;
        }
        guard.global_active += 1;
        guard
            .per_session
            .insert(session_id.to_owned(), session_active + 1);
        Some(FileWorkPermit {
            tracker: Arc::clone(self),
            session_id: session_id.to_owned(),
        })
    }

    fn counts(&self, session_id: &str) -> (usize, usize) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            guard.per_session.get(session_id).copied().unwrap_or(0),
            guard.global_active,
        )
    }
}

struct FileWorkPermit {
    tracker: Arc<FileConcurrencyTracker>,
    session_id: String,
}

impl Drop for FileWorkPermit {
    fn drop(&mut self) {
        let mut guard = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.global_active = guard.global_active.saturating_sub(1);
        if let Some(count) = guard.per_session.get_mut(&self.session_id) {
            if *count <= 1 {
                guard.per_session.remove(&self.session_id);
            } else {
                *count -= 1;
            }
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Optional deterministic hook invoked inside the blocking worker closure while
/// holding the active `FileWorkPermit`, used by tests to verify timeout/cancellation
/// and permit-retention semantics without relying on wall-clock sleeps.
pub type BlockingWorkHook = Arc<dyn Fn(&str, &Arc<AtomicBool>) + Send + Sync>;

/// Daemon-side safe read-only file service bound to paired identity, configured
/// instances (with allow-root FDs pinned at service startup) and persisted local
/// `chat.sqlite` session bindings. Never launches any Agent adapter or subprocess.
pub struct FileService {
    environment_id: String,
    paired_system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    definitions: Vec<InstanceDef>,
    pinned_allowed_roots: HashMap<String, Vec<PinnedAllowedRoot>>,
    chat: Arc<ChatService>,
    concurrency: Arc<FileConcurrencyTracker>,
    max_serialized_bytes: usize,
    max_read_bytes: usize,
    max_tree_nodes: usize,
    request_timeout: Duration,
    work_hook: Option<BlockingWorkHook>,
}

impl FileService {
    pub fn new(
        environment_id: impl Into<String>,
        paired_system_account: impl Into<String>,
        definitions: Vec<InstanceDef>,
        chat: Arc<ChatService>,
    ) -> Self {
        let paired = paired_system_account.into();
        let (actual_account, account_error) = match current_system_account() {
            Ok(actual) if actual == paired => (Some(actual), None),
            Ok(_) => (None, Some("execution_account_mismatch")),
            Err(_) => (None, Some("execution_account_unavailable")),
        };
        let pinned_allowed_roots = definitions
            .iter()
            .map(|def| {
                (
                    def.id.clone(),
                    pin_allowed_directories(&def.allowed_directories),
                )
            })
            .collect();
        Self {
            environment_id: environment_id.into(),
            paired_system_account: paired,
            actual_account,
            account_error,
            definitions,
            pinned_allowed_roots,
            chat,
            concurrency: Arc::new(FileConcurrencyTracker::new(
                FILE_MAX_CONCURRENT_PER_SESSION,
                FILE_MAX_CONCURRENT_GLOBAL,
            )),
            max_serialized_bytes: FILE_RESPONSE_MAX_BYTES,
            max_read_bytes: FILE_READ_MAX_BYTES,
            max_tree_nodes: FILE_TREE_MAX_NODES,
            request_timeout: Duration::from_secs(FILE_REQUEST_TIMEOUT_SECS),
            work_hook: None,
        }
    }

    pub fn with_max_serialized_bytes(mut self, max_bytes: usize) -> Self {
        self.max_serialized_bytes = max_bytes;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_max_read_bytes(mut self, max_bytes: usize) -> Self {
        self.max_read_bytes = max_bytes;
        self
    }

    pub fn with_max_tree_nodes(mut self, max_nodes: usize) -> Self {
        self.max_tree_nodes = max_nodes;
        self
    }

    pub fn with_concurrency_limits(mut self, max_per_session: usize, max_global: usize) -> Self {
        self.concurrency = Arc::new(FileConcurrencyTracker::new(max_per_session, max_global));
        self
    }

    pub fn with_work_hook(mut self, hook: BlockingWorkHook) -> Self {
        self.work_hook = Some(hook);
        self
    }

    /// Snapshot of `(session_active_workers, global_active_workers)` currently holding permits.
    pub fn active_worker_counts(&self, session_id: &str) -> (usize, usize) {
        self.concurrency.counts(session_id)
    }

    fn error_response(
        &self,
        request: &FileRequest,
        connection_generation: u64,
        error: &'static str,
    ) -> FileResponse {
        FileResponse {
            message_type: FILE_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            session_id: request.session_id.clone(),
            environment_id: request.environment_id.clone(),
            instance_id: request.instance_id.clone(),
            connection_generation,
            root: request.root.clone(),
            action: request.action.clone(),
            path: request.path.clone(),
            ok: false,
            complete: false,
            truncated: false,
            truncation_reason: None,
            content_kind: None,
            nodes: Vec::new(),
            content: None,
            size_bytes: None,
            digest: None,
            error: Some(error.to_owned()),
        }
    }

    fn enforce_serialized_limit(
        &self,
        request: &FileRequest,
        connection_generation: u64,
        response: FileResponse,
    ) -> FileResponse {
        match serde_json::to_vec(&response) {
            Ok(bytes) if bytes.len() <= self.max_serialized_bytes => response,
            _ => self.error_response(request, connection_generation, "response_too_large"),
        }
    }

    pub async fn handle(
        &self,
        request: FileRequest,
        current_server_generation: Option<u64>,
    ) -> FileResponse {
        let effective_generation = current_server_generation
            .filter(|generation| *generation > 0)
            .unwrap_or(request.expected_generation);

        #[cfg(not(target_os = "linux"))]
        {
            return self.error_response(&request, effective_generation, "unsupported_platform");
        }

        if request.message_type != FILE_REQUEST_TYPE
            || !is_valid_chat_request_id(&request.request_id)
            || request.session_id.is_empty()
            || !is_valid_instance_id(&request.instance_id)
            || !matches!(request.action.as_str(), FILE_ACTION_TREE | FILE_ACTION_READ)
        {
            return self.error_response(&request, effective_generation, "invalid_request");
        }
        if request.environment_id != self.environment_id {
            return self.error_response(&request, effective_generation, "environment_mismatch");
        }
        if let Some(error) = self.account_error {
            return self.error_response(&request, effective_generation, error);
        }
        let Some(actual_account) = self.actual_account.as_deref() else {
            return self.error_response(
                &request,
                effective_generation,
                "execution_account_unavailable",
            );
        };
        if request.expected_system_account != self.paired_system_account
            || self.paired_system_account != actual_account
        {
            return self.error_response(
                &request,
                effective_generation,
                "execution_account_mismatch",
            );
        }
        if request.expected_generation == 0
            || current_server_generation != Some(request.expected_generation)
        {
            return self.error_response(&request, effective_generation, "generation_mismatch");
        }

        let Some(instance) = self
            .definitions
            .iter()
            .find(|def| def.id == request.instance_id)
        else {
            return self.error_response(&request, effective_generation, "instance_not_found");
        };
        if let Some(configured_account) = instance.system_account.as_deref()
            && configured_account != actual_account
        {
            return self.error_response(&request, effective_generation, "account_mismatch");
        }

        // Verify persisted Daemon-local session binding in `chat.sqlite`.
        let persisted = match self.chat.session_file_binding(&request.session_id) {
            Ok(Some(binding)) => binding,
            Ok(None) | Err(_) => {
                return self.error_response(
                    &request,
                    effective_generation,
                    "session_binding_mismatch",
                );
            }
        };
        if persisted.environment_id != request.environment_id
            || persisted.instance_id != request.instance_id
            || persisted.directory != request.root
        {
            return self.error_response(&request, effective_generation, "session_binding_mismatch");
        }

        let is_tree = request.action == FILE_ACTION_TREE;
        if let Err(code) = validate_relative_file_path(&request.path, is_tree) {
            return self.error_response(&request, effective_generation, code);
        }
        let max_depth = if is_tree {
            match request.max_depth {
                None => FILE_TREE_MAX_DEPTH,
                Some(depth) if (1..=FILE_TREE_MAX_DEPTH).contains(&depth) => depth,
                Some(_) => {
                    return self.error_response(&request, effective_generation, "invalid_request");
                }
            }
        } else {
            if request.max_depth.is_some() {
                return self.error_response(&request, effective_generation, "invalid_request");
            }
            0
        };

        let pinned_roots = self
            .pinned_allowed_roots
            .get(&instance.id)
            .cloned()
            .unwrap_or_default();
        if pinned_roots.is_empty() {
            return self.error_response(&request, effective_generation, "invalid_directory");
        }

        // Acquire BOTH per-session and global worker permits BEFORE spawning blocking work.
        // The permit is moved into the blocking closure so it remains held for the entire
        // real OS worker lifetime, even if the async wait times out or is cancelled.
        let Some(permit) = self.concurrency.try_acquire(&request.session_id) else {
            return self.error_response(
                &request,
                effective_generation,
                "concurrency_limit_exceeded",
            );
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));

        let root_path = PathBuf::from(&persisted.directory);
        let rel_path = request.path.clone();
        let max_read_bytes = self.max_read_bytes;
        let max_tree_nodes = self.max_tree_nodes;
        let worker_cancelled = Arc::clone(&cancelled);
        let work_hook = self.work_hook.clone();

        let task = tokio::task::spawn_blocking(move || {
            let _held_permit = permit;
            if let Some(hook) = work_hook {
                hook(&rel_path, &worker_cancelled);
            }
            if worker_cancelled.load(Ordering::Acquire) {
                return Err(FileOpError::Cancelled);
            }
            if is_tree {
                safe_list_tree_pinned(
                    &root_path,
                    &pinned_roots,
                    &rel_path,
                    max_depth,
                    max_tree_nodes,
                    &worker_cancelled,
                )
                .map(OperationResult::Tree)
            } else {
                safe_read_file_pinned(
                    &root_path,
                    &pinned_roots,
                    &rel_path,
                    max_read_bytes,
                    &worker_cancelled,
                )
                .map(OperationResult::Read)
            }
        });

        let result = match tokio::time::timeout(self.request_timeout, task).await {
            Ok(Ok(Ok(res))) => res,
            Ok(Ok(Err(err))) => {
                return self.error_response(&request, effective_generation, err.as_code());
            }
            Ok(Err(_)) => {
                return self.error_response(&request, effective_generation, "unreadable");
            }
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                return self.error_response(&request, effective_generation, "timeout");
            }
        };

        let response = match result {
            OperationResult::Tree(tree) => FileResponse {
                message_type: FILE_RESPONSE_TYPE.to_owned(),
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                environment_id: request.environment_id.clone(),
                instance_id: request.instance_id.clone(),
                connection_generation: effective_generation,
                root: request.root.clone(),
                action: request.action.clone(),
                path: request.path.clone(),
                ok: true,
                complete: tree.complete,
                truncated: tree.truncated,
                truncation_reason: tree.truncation_reason,
                content_kind: Some(FileContentKind::Tree),
                nodes: tree.nodes,
                content: None,
                size_bytes: None,
                digest: None,
                error: None,
            },
            OperationResult::Read(read) => match read {
                ReadFileOutcome::Text {
                    content,
                    size_bytes,
                    complete,
                    truncated,
                    digest,
                } => FileResponse {
                    message_type: FILE_RESPONSE_TYPE.to_owned(),
                    request_id: request.request_id.clone(),
                    session_id: request.session_id.clone(),
                    environment_id: request.environment_id.clone(),
                    instance_id: request.instance_id.clone(),
                    connection_generation: effective_generation,
                    root: request.root.clone(),
                    action: request.action.clone(),
                    path: request.path.clone(),
                    ok: true,
                    complete,
                    truncated,
                    truncation_reason: truncated.then(|| "max_bytes".to_owned()),
                    content_kind: Some(FileContentKind::Text),
                    nodes: Vec::new(),
                    content: Some(content),
                    size_bytes: Some(size_bytes),
                    digest,
                    error: None,
                },
                ReadFileOutcome::Binary {
                    size_bytes,
                    truncated,
                } => FileResponse {
                    message_type: FILE_RESPONSE_TYPE.to_owned(),
                    request_id: request.request_id.clone(),
                    session_id: request.session_id.clone(),
                    environment_id: request.environment_id.clone(),
                    instance_id: request.instance_id.clone(),
                    connection_generation: effective_generation,
                    root: request.root.clone(),
                    action: request.action.clone(),
                    path: request.path.clone(),
                    ok: true,
                    complete: false,
                    truncated,
                    truncation_reason: truncated.then(|| "max_bytes".to_owned()),
                    content_kind: Some(FileContentKind::Binary),
                    nodes: Vec::new(),
                    content: None,
                    size_bytes: Some(size_bytes),
                    digest: None,
                    error: None,
                },
                ReadFileOutcome::InvalidUtf8 {
                    size_bytes,
                    truncated,
                } => FileResponse {
                    message_type: FILE_RESPONSE_TYPE.to_owned(),
                    request_id: request.request_id.clone(),
                    session_id: request.session_id.clone(),
                    environment_id: request.environment_id.clone(),
                    instance_id: request.instance_id.clone(),
                    connection_generation: effective_generation,
                    root: request.root.clone(),
                    action: request.action.clone(),
                    path: request.path.clone(),
                    ok: true,
                    complete: false,
                    truncated,
                    truncation_reason: truncated.then(|| "max_bytes".to_owned()),
                    content_kind: Some(FileContentKind::InvalidUtf8),
                    nodes: Vec::new(),
                    content: None,
                    size_bytes: Some(size_bytes),
                    digest: None,
                    error: None,
                },
            },
        };

        self.enforce_serialized_limit(&request, effective_generation, response)
    }
}

enum OperationResult {
    Tree(TreeOutcome),
    Read(ReadFileOutcome),
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn classify_file_bytes_uses_fstat_size_uniformly_across_all_variants() {
        // Simulate a file whose fstat size differs from bytes actually read (e.g. concurrent shrink).
        let text = classify_file_bytes(b"abc", 99, 1024);
        assert!(matches!(
            text,
            ReadFileOutcome::Text {
                size_bytes: 99,
                complete: true,
                truncated: false,
                ..
            }
        ));

        let trunc = classify_file_bytes(b"abcdef", 99, 4);
        assert!(matches!(
            trunc,
            ReadFileOutcome::Text {
                size_bytes: 99,
                complete: false,
                truncated: true,
                digest: None,
                ..
            }
        ));

        let bin = classify_file_bytes(b"a\0b", 99, 1024);
        assert!(matches!(
            bin,
            ReadFileOutcome::Binary {
                size_bytes: 99,
                truncated: false,
            }
        ));

        let bad = classify_file_bytes(b"a\xffb", 99, 1024);
        assert!(matches!(
            bad,
            ReadFileOutcome::InvalidUtf8 {
                size_bytes: 99,
                truncated: false,
            }
        ));
    }
}
