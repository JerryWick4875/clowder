//! Open one component at a time. Never resolve a catalog path through Win32.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem::*, System::SystemServices::*},
    Win32::{
        Foundation::{OBJ_DONT_REPARSE, UNICODE_STRING},
        Storage::FileSystem::*,
        System::{
            IO::IO_STATUS_BLOCK,
            Memory::{CreateFileMappingW, PAGE_READONLY, SEC_IMAGE_NO_EXECUTE},
            SystemServices::FILE_READ_ONLY_VOLUME,
        },
    },
};

use super::InstanceDef;

pub(super) fn verify(scope: &str, def: &InstanceDef) -> Result<(), &'static str> {
    let (pinned, ids) = snapshot(scope, def)?;
    if image(pinned.last().ok_or("binary")?).is_none() {
        return Err("binary");
    }
    // Keep every ancestor open without delete sharing while resolving the
    // original drive and all names again. Never issue a reusable path grant.
    if snapshot(scope, def)?.1 != ids {
        return Err("--inspect-root");
    }
    Ok(())
}

pub(super) type Identity = (u32, u32, u32);

pub(super) fn snapshot(
    scope: &str,
    def: &InstanceDef,
) -> Result<(Vec<File>, Vec<Identity>), &'static str> {
    let device = local_device(scope).ok_or("--inspect-root")?;
    let volume = open(None, &format!("{device}\\"), FILE_TRAVERSE).ok_or("--inspect-root")?;
    let volume_id = identity(&volume, false)
        .filter(|_| fixed_ntfs(&volume))
        .ok_or("--inspect-root")?;
    let mut files = vec![volume];
    let mut ids = vec![volume_id];
    let directories = def.allowed_directories.iter().map(|path| {
        (
            "allowed_directories",
            path,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        )
    });
    let root = (
        "root",
        &def.root,
        FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
    );
    let binary = ("binary", &def.binary, FILE_GENERIC_READ | FILE_EXECUTE);
    for (field, path, access) in std::iter::once(root).chain(directories).chain([binary]) {
        let path = path.to_str().ok_or(field)?;
        let mut parent = 0;
        let mut parts = path[3..].split('\\').peekable();
        while let Some(name) = parts.next() {
            let leaf = parts.peek().is_none();
            let rights = if leaf { access } else { FILE_TRAVERSE };
            let file = open(Some(&files[parent]), name, rights).ok_or(field)?;
            let id = identity(&file, leaf && field == "binary").ok_or(field)?;
            if id.0 != volume_id.0 || (leaf && !same_path(&file, &device, path)) {
                return Err(field);
            }
            parent = files.len();
            files.push(file);
            ids.push(id);
        }
    }
    Ok((files, ids))
}

// Query the drive link locally before opening anything. Reject network,
// redirected and SUBST names instead of following a mutable DOS device alias.
pub(super) fn local_device(scope: &str) -> Option<String> {
    let drive = [scope.as_bytes()[0] as u16, b':' as u16, 0];
    let mut target = [0u16; 512];
    // SAFETY: terminated drive name and writable UTF-16 buffer.
    if unsafe { QueryDosDeviceW(drive.as_ptr(), target.as_mut_ptr(), target.len() as u32) } == 0 {
        return None;
    }
    let first = target.split(|&c| c == 0).next()?;
    let device = String::from_utf16(first).ok()?;
    let number = device.strip_prefix(r"\Device\HarddiskVolume")?;
    (!number.is_empty() && number.bytes().all(|c| c.is_ascii_digit())).then_some(device)
}

pub(super) fn fixed_ntfs(file: &File) -> bool {
    let mut info = FILE_FS_DEVICE_INFORMATION::default();
    let mut name = [0u16; 32];
    let mut flags = 0;
    let raw = file.as_raw_handle();
    // SAFETY: synchronous handle, fixed-size device information and writable
    // output buffers. No volume label or mounted path needs to be resolved.
    unsafe {
        NtQueryVolumeInformationFile(
            raw,
            &mut IO_STATUS_BLOCK::default(),
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            FileFsDeviceInformation,
        ) == 0
            && info.DeviceType == FILE_DEVICE_DISK
            && info.Characteristics
                & (FILE_READ_ONLY_DEVICE | FILE_REMOTE_DEVICE | FILE_REMOVABLE_MEDIA)
                == 0
            && GetVolumeInformationByHandleW(
                raw,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                name.as_mut_ptr(),
                name.len() as u32,
            ) != 0
            && flags & FILE_READ_ONLY_VOLUME == 0
            && name[..5].iter().copied().eq("NTFS\0".encode_utf16())
    }
}

pub(super) fn open(parent: Option<&File>, name: &str, access: u32) -> Option<File> {
    open_native(parent, name, access, None).ok()
}

pub(super) fn open_native(
    parent: Option<&File>,
    name: &str,
    access: u32,
    create: Option<&windows_sys::Win32::Security::SECURITY_DESCRIPTOR>,
) -> Result<File, i32> {
    let mut wide: Vec<_> = name.encode_utf16().collect();
    let bytes = u16::try_from(size_of_val(wide.as_slice()))
        .map_err(|_| windows_sys::Win32::Foundation::STATUS_INVALID_PARAMETER)?;
    let text = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.map_or(null_mut(), AsRawHandle::as_raw_handle),
        ObjectName: &text,
        Attributes: OBJ_DONT_REPARSE,
        SecurityDescriptor: create.map_or(null(), std::ptr::from_ref),
        ..Default::default()
    };
    let mut raw = null_mut();
    // Only a supplied security descriptor enables exclusive creation.
    // Existing paths are opened without truncation or delete sharing.
    let share = if create.is_some() {
        0
    } else if access & FILE_GENERIC_READ == FILE_GENERIC_READ {
        FILE_SHARE_READ
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    };
    // SAFETY: all counted strings and the parent remain live through the
    // synchronous call. Only a successful open transfers handle ownership.
    unsafe {
        let status = NtCreateFile(
            &mut raw,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut IO_STATUS_BLOCK::default(),
            null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            if create.is_some() {
                FILE_CREATE
            } else {
                FILE_OPEN
            },
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
            null(),
            0,
        );
        if status != 0 {
            return Err(status);
        }
        Ok(File::from_raw_handle(raw))
    }
}

pub(super) fn identity(file: &File, binary: bool) -> Option<Identity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: borrowed live handle and correctly sized output structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let attrs = info.dwFileAttributes;
    if attrs
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_REPARSE_POINT)
        != 0
        || (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) == binary
        || (binary && info.nNumberOfLinks != 1)
        || (info.nFileIndexHigh == 0 && info.nFileIndexLow == 0)
    {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

pub(super) fn same_path(file: &File, device: &str, path: &str) -> bool {
    // Reject alternate spellings such as a short name for a shell executable.
    let expected: Vec<_> = device
        .encode_utf16()
        .chain(path[2..].encode_utf16())
        .collect();
    let mut actual = vec![0u16; expected.len() + 1];
    // SAFETY: writable UTF-16 buffer including room for the terminator.
    let size = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            actual.as_mut_ptr(),
            actual.len() as u32,
            VOLUME_NAME_NT,
        )
    };
    size as usize == expected.len() && actual.starts_with(&expected)
}

fn image(mut file: &File) -> Option<()> {
    let mut dos = [0; 64];
    file.read_exact(&mut dos).ok()?;
    let offset = u32::from_le_bytes(dos[60..64].try_into().ok()?);
    file.seek(SeekFrom::Start(offset as u64)).ok()?;
    let mut pe = [0; 94];
    file.read_exact(&mut pe).ok()?;
    // PE signature, AMD64, executable but not DLL, PE32+, nonzero entry
    // point and a Windows GUI or console subsystem.
    if &dos[..2] != b"MZ"
        || &pe[..6] != b"PE\0\0\x64\x86"
        || pe[22] & 2 == 0
        || pe[23] & 0x20 != 0
        || pe[24..26] != [0x0b, 2]
        || pe[40..44] == [0; 4]
        || !matches!(&pe[92..94], [2 | 3, 0])
    {
        return None;
    }
    // SAFETY: create an unnamed non-executable image section on the same
    // handle. Let Windows validate the image; never map a view or load code.
    unsafe {
        let section = CreateFileMappingW(
            file.as_raw_handle(),
            null(),
            PAGE_READONLY | SEC_IMAGE_NO_EXECUTE,
            0,
            0,
            null(),
        );
        if section.is_null() {
            return None;
        }
        drop(OwnedHandle::from_raw_handle(section));
    }
    Some(())
}
