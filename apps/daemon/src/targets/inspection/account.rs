//! Bind the process token to a local SAM entry without resolving arbitrary names.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_TOKEN, GetLastError, HANDLE},
    NetworkManagement::NetManagement::*,
    Security::*,
    System::{Threading::*, WindowsProgramming::GetUserNameW},
};

#[derive(PartialEq)]
pub(super) struct Account {
    pub name: String,
    pub sid: Vec<u32>,
}

pub(super) fn ordinary_user() -> Option<Account> {
    // SAFETY: each successful open returns one handle, consumed once. Filesystem
    // access must use the same identity as the primary token being inspected.
    let token = unsafe {
        let mut raw = null_mut();
        if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw) != 0 {
            drop(OwnedHandle::from_raw_handle(raw));
            return None;
        }
        if GetLastError() != ERROR_NO_TOKEN
            || OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) == 0
        {
            return None;
        }
        OwnedHandle::from_raw_handle(raw)
    };
    let raw = token.as_raw_handle();
    if token_word(raw, TokenElevation)? != 0
        || token_word(raw, TokenElevationType)? != TokenElevationTypeDefault as u32
        || !member(WinLocalAccountSid)?
        || member(WinBuiltinAdministratorsSid)?
        || member(WinLocalAccountAndAdministratorSid)?
    {
        return None;
    }

    let mut name = [0u16; 257];
    let mut count = name.len() as u32;
    let mut user = [0usize; 32];
    let mut used = 0;
    let mut data = null_mut();
    let sid_words;
    // SAFETY: the aligned buffer holds TOKEN_USER and the SID for the whole
    // comparison. Only a successful level-23 local lookup yields USER_INFO_23.
    unsafe {
        if GetTokenInformation(
            raw,
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut used,
        ) == 0
            || GetUserNameW(name.as_mut_ptr(), &mut count) == 0
            || count <= 1
            || NetUserGetInfo(null(), name.as_ptr(), 23, &mut data) != 0
            || data.is_null()
        {
            return None;
        }
        let info = &*data.cast::<USER_INFO_23>();
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let matches = info.usri23_flags & (UF_ACCOUNTDISABLE | UF_NORMAL_ACCOUNT)
            == UF_NORMAL_ACCOUNT
            && !info.usri23_user_sid.is_null()
            && EqualSid(sid, info.usri23_user_sid) != 0;
        NetApiBufferFree(data.cast());
        if !matches {
            return None;
        }
        // A SID consists of an eight-byte header and 32-bit subauthorities.
        sid_words =
            std::slice::from_raw_parts(sid.cast::<u32>(), GetLengthSid(sid) as usize / 4).to_vec();
    }
    Some(Account {
        name: String::from_utf16(&name[..count as usize - 1]).ok()?,
        sid: sid_words,
    })
}

fn token_word(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<u32> {
    let mut value = 0u32;
    let mut len = 0;
    // SAFETY: both elevation queries return a single 32-bit word.
    let ok = unsafe { GetTokenInformation(token, class, (&raw mut value).cast(), 4, &mut len) };
    (ok != 0 && len == 4).then_some(value)
}

fn member(kind: WELL_KNOWN_SID_TYPE) -> Option<bool> {
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut len = size_of_val(&sid) as u32;
    let mut enabled = 0;
    // SAFETY: SID storage lives across both calls. With no thread token a null
    // handle makes Windows duplicate the primary token for the membership test.
    unsafe {
        if CreateWellKnownSid(kind, null_mut(), sid.as_mut_ptr().cast(), &mut len) == 0
            || CheckTokenMembership(null_mut(), sid.as_mut_ptr().cast(), &mut enabled) == 0
        {
            return None;
        }
    }
    Some(enabled != 0)
}
