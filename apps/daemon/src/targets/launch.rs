//! Shared launch restrictions for catalog validation and the Unix adapter.
use std::path::{Component, Path};

/// Entry-point basenames that must never be an MCP server command or an
/// `InstanceDef.binary`: shells, code-string interpreters and wrappers that can
/// re-enter a shell or signal a whole process group.
pub const MCP_REJECTED_ENTRY_BASENAMES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "env",
    "xargs",
    "eval",
    "exec",
    "nohup",
    "busybox",
    "setsid",
    "script",
    "timeout",
    "nice",
    "stdbuf",
    "unshare",
    "nsenter",
    "strace",
    "find",
];

/// True when `name` is a rejected entry-point basename (also covers the
/// dynamic-loader family `ld-linux*`, which can start arbitrary binaries).
pub fn rejected_entry_basename(name: &str) -> bool {
    MCP_REJECTED_ENTRY_BASENAMES.contains(&name) || name.starts_with("ld-linux")
}

/// True when `path` is a normalized absolute path: rooted, made only of plain
/// components, without `.`/`..`/prefix/root repetitions.
pub fn normalized_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// True when `path` or, if it resolves, its canonical target has a rejected
/// entry-point basename. A symlink `/opt/x -> /bin/bash` is caught by the
/// canonical check; a missing path keeps the declared-name result so existing
/// load semantics (unknown binary = not installed at launch) stay unchanged.
pub fn rejected_entry_path(path: &Path) -> bool {
    let declared = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(rejected_entry_basename);
    if declared {
        return true;
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|canonical| {
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .map(rejected_entry_basename)
        })
        .unwrap_or(false)
}

/// True when an argv item switches an interpreter/wrapper into inline
/// command or eval mode. Matching is ASCII case-insensitive and covers
/// GNU/PowerShell long forms and attached short options (`-cCODE`, `-e...`).
///
/// Windows `cmd`-style switches `/c`, `/e` and `/k` match only exactly or as
/// `:`-suffixed forms (`/c:...`); a Linux absolute path such as `/etc/...`,
/// `/cache/...` or `/custom/...` is never treated as a switch. The command
/// entry (`argv[0]`) is validated separately as an absolute path.
pub fn rejected_command_flag(item: &str) -> bool {
    let lower = item.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "-c",
        "-e",
        "-k",
        "-lc",
        "-ec",
        "-ic",
        "-xc",
        "/c",
        "/e",
        "/k",
        "--eval",
        "-eval",
        "--command",
        "-command",
        "--encodedcommand",
        "-encodedcommand",
        "-enc",
        "--enc",
    ];
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    if ["/c", "/e", "/k"].iter().any(|prefix| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(':'))
    }) {
        return true;
    }
    [
        "-c",
        "-e",
        "--eval",
        "--command",
        "--encodedcommand",
        "-command",
        "-encodedcommand",
        "-enc",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Substrings that only make sense when a shell would interpret the argument:
/// command substitution, redirection, pipes and shell conjunctions.
pub const MCP_SHELL_METACHARACTERS: &[&str] = &["`", "$(", ">", "<", "|", ";", "&&", "||"];

/// Check executable permission for the effective OS identity (including ACLs
/// and supplementary groups on Unix), not merely any execute bit.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn executable_present(_: &Path) -> bool {
    // The Windows factory must prove availability from its live job.
    false
}

#[cfg(unix)]
pub fn executable_present(binary: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(binary) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = CString::new(binary.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}
