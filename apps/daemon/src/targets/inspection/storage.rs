//! Keep the NTFS path pinned from the first permission check through publication.
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
    },
    Win32::{
        Foundation::{GENERIC_ALL, GENERIC_WRITE, LocalFree, STATUS_OBJECT_NAME_NOT_FOUND},
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            Cryptography::*,
            *,
        },
        Storage::FileSystem::*,
        System::{
            IO::IO_STATUS_BLOCK,
            SystemServices::{
                ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION,
            },
        },
    },
};

use super::{
    account::{Account, ordinary_user},
    local_path, paths,
};

const NAME: &str = "identity.dpapi";
const TEMP: &str = "identity.dpapi.tmp";
const UNSAFE: &str = "请使用普通本机账号，核对 --state-dir 的本地 NTFS 路径、所有者和私有权限。";
const UNREADABLE: &str =
    "无法安全读取本机身份。请核对账号和权限，身份损坏时先在 Web 撤销再重新配对。";
const UNSAVED: &str = "无法安全保存身份。请先在 Web 撤销新签发的身份，再使用新的私有目录配对。";

pub struct WindowsState {
    pub(super) account: Account,
    pub(super) path: String,
    directories: Vec<File>,
}

impl WindowsState {
    pub fn open(path: &str) -> Result<Self, &'static str> {
        let account = ordinary_user().ok_or(UNSAFE)?;
        let directories = pinned(&account, path, false).ok_or(UNSAFE)?;
        Ok(Self {
            account,
            path: path.to_owned(),
            directories,
        })
    }

    pub fn account(&self) -> &str {
        &self.account.name
    }

    pub fn ca_certificate(&self, path: &str) -> Result<Vec<u8>, &'static str> {
        let error = "请核对 --ca-cert 的本地 NTFS 路径和权限。";
        let files = pinned(&self.account, path, true).ok_or(error)?;
        read_limited(files.last().ok_or(error)?).ok_or(error)
    }

    pub(super) fn directory(&self) -> Result<&File, &'static str> {
        let other = Self::open(&self.path)?;
        let dir = self.directories.last().ok_or(UNSAFE)?;
        if other.account != self.account
            || paths::identity(dir, false).ok_or(UNSAFE)?
                != paths::identity(other.directories.last().ok_or(UNSAFE)?, false).ok_or(UNSAFE)?
        {
            return Err(UNSAFE);
        }
        Ok(dir)
    }

    pub fn reserve(&self) -> Result<PendingIdentity<'_>, &'static str> {
        let dir = self.directory()?;
        let probe = b"clowder";
        if self
            .protect(probe, true)
            .and_then(|data| self.protect(&data, false))
            .as_deref()
            != Some(probe)
        {
            return Err("当前用户 DPAPI 不可用，请核对本机用户配置。");
        }
        let file = self
            .account
            .create(dir)
            .ok_or("无法独占创建身份临时文件。请核对目录权限及是否有配对尚未结束。")?;
        let pending = PendingIdentity {
            store: self,
            file: Some(file),
        };
        pending.checked_file().ok_or(UNSAFE)?;
        // Check absence only once we hold the exclusive reservation. A
        // competing pair may have just renamed its temporary file.
        if !matches!(
            paths::open_native(Some(dir), NAME, FILE_GENERIC_READ, None),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        ) {
            return Err("无法确认状态目录没有身份文件，拒绝覆盖。请核对原身份或改用新的私有目录。");
        }
        Ok(pending)
    }

    pub fn load(&self) -> Result<Vec<u8>, &'static str> {
        let file =
            paths::open(Some(self.directory()?), NAME, FILE_GENERIC_READ).ok_or(UNREADABLE)?;
        if paths::identity(&file, true).is_none() || !self.account.permits(&file, true, true) {
            return Err(UNREADABLE);
        }
        read_limited(&file)
            .and_then(|bytes| self.protect(&bytes, false))
            .ok_or(UNREADABLE)
    }

    fn protect(&self, bytes: &[u8], encrypt: bool) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into().ok()?,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: size_of_val(self.account.sid.as_slice()) as u32,
            pbData: self.account.sid.as_ptr().cast_mut().cast(),
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: DPAPI borrows input and SID only during this call. Copy the
        // LocalAlloc output before releasing it. Never enable machine scope.
        unsafe {
            let ok = if encrypt {
                CryptProtectData(
                    &input,
                    null(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            };
            if ok == 0 || out.pbData.is_null() {
                return None;
            }
            let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData.cast());
            Some(result)
        }
    }
}

fn read_limited(file: &File) -> Option<Vec<u8>> {
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}

pub(super) fn pinned(account: &Account, path: &str, regular_file: bool) -> Option<Vec<File>> {
    if !local_path(path) {
        return None;
    }
    let device = paths::local_device(path)?;
    let root = paths::open(None, &format!("{device}\\"), FILE_TRAVERSE | READ_CONTROL)?;
    if !paths::fixed_ntfs(&root) || !account.permits(&root, false, false) {
        return None;
    }
    let serial = paths::identity(&root, false)?.0;
    let mut chain = vec![root];
    let mut parts = path[3..].split('\\').peekable();
    while let Some(name) = parts.next() {
        let leaf = parts.peek().is_none();
        let regular = leaf && regular_file;
        let rights = if regular {
            FILE_GENERIC_READ
        } else {
            FILE_TRAVERSE | READ_CONTROL
        };
        let file = paths::open(chain.last(), name, rights)?;
        if paths::identity(&file, regular)?.0 != serial
            || !account.permits(&file, leaf && !regular_file, regular)
            || (leaf && !paths::same_path(&file, &device, path))
        {
            return None;
        }
        chain.push(file);
    }
    Some(chain)
}

impl Account {
    fn create(&self, dir: &File) -> Option<File> {
        self.with_acl(0, |descriptor| {
            paths::open_native(
                Some(dir),
                TEMP,
                FILE_GENERIC_WRITE | DELETE | READ_CONTROL,
                Some(descriptor),
            )
            .ok()
        })
    }

    pub(super) fn create_home(&self, path: &str) -> Option<()> {
        let name: Vec<_> = path.encode_utf16().chain([0]).collect();
        self.with_acl(OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE, |descriptor| {
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::from_mut(descriptor).cast(),
                bInheritHandle: 0,
            };
            // SAFETY: terminated name and live descriptor for this synchronous call.
            (unsafe { CreateDirectoryW(name.as_ptr(), &attrs) } != 0).then_some(())
        })
    }

    fn with_acl<T>(
        &self,
        flags: u32,
        create: impl FnOnce(&mut SECURITY_DESCRIPTOR) -> Option<T>,
    ) -> Option<T> {
        let mut storage = [0u32; 64];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        // SAFETY: aligned ACL fits one maximum size SID. Both buffers remain
        // live through the create operation, which copies the security descriptor.
        unsafe {
            if InitializeAcl(acl, size_of_val(&storage) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAceEx(
                    acl,
                    ACL_REVISION,
                    flags,
                    FILE_ALL_ACCESS,
                    self.sid.as_ptr().cast_mut().cast(),
                ) == 0
                || InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) == 0
                || SetSecurityDescriptorDacl(sd, 1, acl, 0) == 0
                || SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
            {
                return None;
            }
        }
        create(&mut descriptor)
    }

    fn private_children(&self, file: &File) -> bool {
        self.check_acl(file, true, false, true)
    }

    pub(super) fn permits(&self, file: &File, private: bool, regular: bool) -> bool {
        self.check_acl(file, private, regular, false)
    }

    fn check_acl(&self, file: &File, private: bool, regular: bool, children: bool) -> bool {
        let (mut owner, mut acl, mut sd) = (null_mut(), null_mut(), null_mut());
        // SAFETY: returned owner and ACL borrow sd until LocalFree. Only
        // inspect standard access-allowed entries in a validated DACL.
        unsafe {
            if GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            ) != 0
            {
                return false;
            }
            let trusted = |sid: PSID, owner: bool| {
                if sid.is_null() || IsValidSid(sid) == 0 {
                    return false;
                }
                if EqualSid(sid, self.sid.as_ptr().cast_mut().cast()) != 0 {
                    return true;
                }
                if private && owner {
                    return false;
                }
                if IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                {
                    return true;
                }
                // Windows Modules Installer can own the system volume root.
                const INSTALLER: [u32; 8] = [
                    0x601, 0x05000000, 80, 956008885, 3418522649, 1831038044, 1853292631,
                    2271478464,
                ];
                !private && EqualSid(sid, INSTALLER.as_ptr().cast_mut().cast()) != 0
            };
            let mut inherits = false;
            let allowed = trusted(owner, true)
                && !acl.is_null()
                && IsValidAcl(acl) != 0
                && (0..(*acl).AceCount).all(|i| {
                    let mut raw = null_mut();
                    if GetAce(acl, u32::from(i), &mut raw) == 0 {
                        return false;
                    }
                    let header = &*raw.cast::<ACE_HEADER>();
                    if !children && u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                        || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
                    {
                        return true;
                    }
                    if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
                        return false;
                    }
                    let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
                    inherits |= u32::from(header.AceFlags) & OBJECT_INHERIT_ACE != 0;
                    let changes = DELETE
                        | WRITE_DAC
                        | WRITE_OWNER
                        | FILE_DELETE_CHILD
                        | FILE_WRITE_ATTRIBUTES
                        | FILE_WRITE_EA
                        | GENERIC_ALL
                        | GENERIC_WRITE
                        | if regular {
                            FILE_WRITE_DATA | FILE_APPEND_DATA
                        } else {
                            0
                        };
                    (!private && ace.Mask & changes == 0)
                        || trusted((&raw const ace.SidStart).cast_mut().cast(), false)
                });
            LocalFree(sd);
            allowed && (!children || inherits)
        }
    }
}

pub struct PendingIdentity<'a> {
    store: &'a WindowsState,
    file: Option<File>,
}

impl PendingIdentity<'_> {
    fn checked_file(&self) -> Option<&File> {
        let file = self.file.as_ref()?;
        paths::identity(file, true)?;
        self.store.account.permits(file, true, true).then_some(file)
    }

    pub fn publish(mut self, bytes: &[u8]) -> Result<(), &'static str> {
        let dir = self.store.directory().map_err(|_| UNSAVED)?;
        let encrypted = self.store.protect(bytes, true).ok_or(UNSAVED)?;
        let mut file = self.checked_file().ok_or(UNSAVED)?;
        file.write_all(&encrypted)
            .and_then(|()| file.sync_all())
            .map_err(|_| UNSAVED)?;
        let name: Vec<_> = NAME.encode_utf16().collect();
        let mut buffer = [0usize; 16];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let length = size_of_val(name.as_slice());
        let size = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName) + length;
        if size > size_of_val(&buffer) {
            return Err(UNSAVED);
        }
        // SAFETY: aligned, zeroed buffer leaves ReplaceIfExists false. The
        // counted name fits the trailing array and both handles remain open.
        unsafe {
            (*info).RootDirectory = dir.as_raw_handle();
            (*info).FileNameLength = length as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast(),
                name.len(),
            );
            if NtSetInformationFile(
                file.as_raw_handle(),
                &mut IO_STATUS_BLOCK::default(),
                info.cast(),
                size as u32,
                FileRenameInformation,
            ) != 0
            {
                return Err(UNSAVED);
            }
        }
        drop(self.file.take());
        Ok(())
    }
}

impl Drop for PendingIdentity<'_> {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: remove only the unpublished file we still hold exclusively.
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of_val(&disposition) as u32,
                )
            } == 0
            {
                eprintln!("未能删除身份临时文件，请核对私有目录后再配对。");
            }
        }
    }
}

#[cfg(test)]
#[test]
fn chat_storage_is_private_exclusive_and_refuses_linked_database() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("state");
    std::fs::create_dir(&dir).unwrap();
    let store = WindowsState::open(dir.to_str().unwrap()).unwrap();
    let first = store.chat_directory().unwrap();
    assert!(store.chat_directory().is_none());
    drop(first);
    let database = dir.join("chat").join("chat.sqlite");
    let journal = database.with_file_name("CHAT.sqlite-journal");
    std::fs::write(&journal, b"test").unwrap();
    assert!(store.chat_directory().is_none());
    std::fs::remove_file(journal).unwrap();
    std::fs::write(&database, b"test").unwrap();
    std::fs::hard_link(&database, dir.join("alias")).unwrap();
    assert!(store.chat_directory().is_none());
}

pub(crate) struct ChatDirectory {
    pub(crate) path: std::path::PathBuf,
    _lock: File,
    _pins: Vec<File>,
}

impl WindowsState {
    pub(crate) fn chat_directory(&self) -> Option<ChatDirectory> {
        use std::os::windows::fs::OpenOptionsExt;
        let parent = self.directory().ok()?;
        let path = format!(r"{}\chat", self.path);
        if matches!(
            paths::open_native(Some(parent), "chat", READ_CONTROL, None),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        ) {
            self.account.create_home(&path)?;
        }
        let mut pins = pinned(&self.account, &path, false)?;
        let dir = pins.last()?;
        if !self.account.private_children(dir) {
            return None;
        }
        let path = std::path::PathBuf::from(path);
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path.join("foreground.lock"))
            .ok()?;
        // Never let SQLite recover an unverified sidecar or follow a link.
        for entry in std::fs::read_dir(&path).ok()? {
            let name = entry.ok()?.file_name();
            if name != "chat.sqlite" && name != "foreground.lock" {
                return None;
            }
        }
        // READ_CONTROL pins the name without denying SQLite write sharing.
        match paths::open_native(Some(dir), "chat.sqlite", READ_CONTROL, None) {
            Ok(file)
                if paths::identity(&file, true).is_some()
                    && self.account.permits(&file, true, true) =>
            {
                pins.push(file)
            }
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => (),
            _ => return None,
        }
        Some(ChatDirectory {
            path,
            _lock: lock,
            _pins: pins,
        })
    }
}
