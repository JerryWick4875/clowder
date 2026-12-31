//! Safe read-only Git status/diff service and worktree metadata validation for
//! Clowder Daemon (ADR-0023).
//!
//! These invariants apply to read requests. The independently authorized
//! Linux commit and patch trials are described in ADR-0042.
//!
//! Security invariants:
//! - Linux-only fail-closed (`#[cfg(not(target_os = "linux"))]` returns `unsupported_platform`).
//! - Never discovers parent `.git` directories: inspects only `<workspace>/.git` relative to
//!   a pinned allow-root FD (`O_NOFOLLOW`, single filesystem `st_dev` check).
//! - Allowed Git metadata roots are `InstanceDef.allowed_directories ∪
//!   InstanceDef.allowed_git_metadata_roots`, each pinned at service startup to an `OwnedFd`
//!   and immutable `(st_dev, st_ino)`.
//! - Linked worktree `.git` files undergo bidirectional verification:
//!   1. `gitdir` and `commondir` both resolve strictly inside pinned metadata roots without
//!      symlinks or mount crossings;
//!   2. `gitdir` lives directly under `commondir/worktrees/<name>` (inode-verified);
//!   3. `gitdir/gitdir` strictly points back to `workspace/.git` (path and inode-verified).
//! - Before spawning any `git` process, `.git/config`, `commondir/config`, and `config.worktree`
//!   are opened via `O_NOFOLLOW` FDs and scanned with a fail-closed parser that rejects
//!   `include.*`, `includeIf.*`, `filter.*`, `core.fsmonitor`, `core.hooksPath`, `core.pager`,
//!   `core.sshCommand`, `core.attributesFile`, `core.excludesFile`, `core.worktree`,
//!   `diff.external`, `diff.*.textconv`, and other execution/external-read keys.
//! - Every `git` subprocess runs in a cleared environment with `GIT_CONFIG_NOSYSTEM=1`,
//!   `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_ATTR_NOSYSTEM=1`, `GIT_OPTIONAL_LOCKS=0`,
//!   `GIT_TERMINAL_PROMPT=0`, `GIT_DISCOVERY_ACROSS_FILESYSTEM=0`, `GIT_LITERAL_PATHSPECS=1`,
//!   fixed read-only flags (`--no-optional-locks`, `--no-pager`, `--no-ext-diff`,
//!   `--no-textconv`, `--ignore-submodules=dirty`, etc.), explicit `--git-dir`/`--work-tree`,
//!   and fixed baselines (`HEAD -> index` / `index -> worktree`).
//! - Each subprocess executes in its own process group (`setpgid(0, 0)`); on timeout,
//!   cancellation, or stdout overflow, the entire process group is terminated with `SIGKILL`
//!   and reaped before returning or releasing worker permits.
//! - Never launches or interacts with any Agent adapter or writes to the repository.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clowder_protocol::{
    FILE_MAX_CONCURRENT_GLOBAL, FILE_MAX_CONCURRENT_PER_SESSION, GIT_ACTION_DIFF,
    GIT_ACTION_STATUS, GIT_CONFIG_SCAN_MAX_BYTES, GIT_DIFF_MAX_BYTES, GIT_MAX_CONCURRENT_GLOBAL,
    GIT_MAX_CONCURRENT_PER_SESSION, GIT_REQUEST_TIMEOUT_SECS, GIT_REQUEST_TYPE,
    GIT_RESPONSE_MAX_BYTES, GIT_RESPONSE_TYPE, GIT_STATUS_MAX_ENTRIES, GitChangeKind,
    GitContentKind, GitDiffScope, GitRepoInfo, GitRequest, GitResponse, GitStatusEntry,
    is_valid_chat_request_id, is_valid_instance_id, validate_relative_file_path,
};
use sha2::{Digest, Sha256};

use crate::chat::ChatService;
use crate::files::{FileOpError, PinnedAllowedRoot};
use crate::targets::{InstanceDef, current_system_account};

const DEFAULT_GIT_BINARY: &str = "/usr/bin/git";
const MAX_POINTER_FILE_BYTES: usize = 4096;
const MAX_STATUS_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_NUMSTAT_STDOUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_SHADOW_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SHADOW_FILES: usize = 20_000;
const MAX_SHADOW_REF_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOpError {
    InvalidDirectory,
    NotAGitRepository,
    GitMetadataOutsideRoot,
    GitConfigForbidden,
    InvalidGitMetadata,
    SymlinkNotAllowed,
    PermissionDenied,
    GitUnavailable,
    GitFailed,
    Timeout,
    UnsupportedPlatform,
}

impl GitOpError {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::InvalidDirectory => "invalid_directory",
            Self::NotAGitRepository => "not_a_git_repository",
            Self::GitMetadataOutsideRoot => "git_metadata_outside_root",
            Self::GitConfigForbidden => "git_config_forbidden",
            Self::InvalidGitMetadata => "invalid_git_metadata",
            Self::SymlinkNotAllowed => "symlink_not_allowed",
            Self::PermissionDenied => "permission_denied",
            Self::GitUnavailable => "git_unavailable",
            Self::GitFailed => "git_failed",
            Self::Timeout => "timeout",
            Self::UnsupportedPlatform => "unsupported_platform",
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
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

/// Lexically resolve `raw` against `base` without touching the filesystem or
/// following symlinks. Rejects empty paths, NUL/control chars, and escapes
/// above `/`.
fn lexical_resolve_path(base: &Path, raw: &str) -> Result<PathBuf, GitOpError> {
    if raw.is_empty()
        || raw.len() > MAX_POINTER_FILE_BYTES
        || raw.chars().any(|ch| ch == '\0' || ch.is_control())
    {
        return Err(GitOpError::InvalidGitMetadata);
    }
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut saw_root = false;
    for component in joined.components() {
        match component {
            Component::RootDir => {
                saw_root = true;
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
            }
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::Prefix(_) => return Err(GitOpError::InvalidGitMetadata),
        }
    }
    if !saw_root {
        return Err(GitOpError::InvalidGitMetadata);
    }
    let mut normalized = PathBuf::from("/");
    for part in parts {
        normalized.push(part);
    }
    Ok(normalized)
}

/// Safe, strictly whitelisted repository format settings extracted during config
/// pre-scanning and rendered into the per-request immutable shadow `GIT_DIR/config`.
/// Executable or external-path keys are never accepted or emitted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SafeGitConfigSummary {
    filemode: Option<bool>,
    ignorecase: Option<bool>,
    precomposeunicode: Option<bool>,
    symlinks: Option<bool>,
    autocrlf: Option<&'static str>,
    eol: Option<&'static str>,
    objectformat: Option<&'static str>,
    refstorage: Option<&'static str>,
}

impl SafeGitConfigSummary {
    fn merge_from(&mut self, other: &Self) {
        if other.filemode.is_some() {
            self.filemode = other.filemode;
        }
        if other.ignorecase.is_some() {
            self.ignorecase = other.ignorecase;
        }
        if other.precomposeunicode.is_some() {
            self.precomposeunicode = other.precomposeunicode;
        }
        if other.symlinks.is_some() {
            self.symlinks = other.symlinks;
        }
        if other.autocrlf.is_some() {
            self.autocrlf = other.autocrlf;
        }
        if other.eol.is_some() {
            self.eol = other.eol;
        }
        if other.objectformat.is_some() {
            self.objectformat = other.objectformat;
        }
        if other.refstorage.is_some() {
            self.refstorage = other.refstorage;
        }
    }

    fn record_safe_key(&mut self, section: &str, key: &str, value: &str) {
        let lower = value.to_ascii_lowercase();
        let parse_bool = |v: &str| match v {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        };
        match (section, key) {
            ("core", "filemode") => self.filemode = parse_bool(&lower),
            ("core", "ignorecase") => self.ignorecase = parse_bool(&lower),
            ("core", "precomposeunicode") => self.precomposeunicode = parse_bool(&lower),
            ("core", "symlinks") => self.symlinks = parse_bool(&lower),
            ("core", "autocrlf") => {
                self.autocrlf = match lower.as_str() {
                    "true" => Some("true"),
                    "false" => Some("false"),
                    "input" => Some("input"),
                    _ => None,
                };
            }
            ("core", "eol") => {
                self.eol = match lower.as_str() {
                    "lf" => Some("lf"),
                    "crlf" => Some("crlf"),
                    "native" => Some("native"),
                    _ => None,
                };
            }
            ("extensions", "objectformat") => {
                self.objectformat = match lower.as_str() {
                    "sha1" => Some("sha1"),
                    "sha256" => Some("sha256"),
                    _ => None,
                };
            }
            ("extensions", "refstorage") => {
                self.refstorage = match lower.as_str() {
                    "files" => Some("files"),
                    "reftable" => Some("reftable"),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn render_shadow_config(&self) -> String {
        let needs_v1 = self.objectformat.is_some() || self.refstorage.is_some();
        let mut out = String::new();
        out.push_str("[core]\n");
        out.push_str(if needs_v1 {
            "\trepositoryformatversion = 1\n"
        } else {
            "\trepositoryformatversion = 0\n"
        });
        out.push_str("\tbare = false\n");
        out.push_str("\tquotePath = false\n");
        out.push_str("\tfsmonitor = false\n");
        out.push_str("\thooksPath = /dev/null\n");
        out.push_str("\tattributesFile = /dev/null\n");
        out.push_str("\texcludesFile = /dev/null\n");
        out.push_str("\tpager = cat\n");
        if let Some(v) = self.filemode {
            out.push_str(&format!("\tfilemode = {v}\n"));
        }
        if let Some(v) = self.ignorecase {
            out.push_str(&format!("\tignorecase = {v}\n"));
        }
        if let Some(v) = self.precomposeunicode {
            out.push_str(&format!("\tprecomposeunicode = {v}\n"));
        }
        if let Some(v) = self.symlinks {
            out.push_str(&format!("\tsymlinks = {v}\n"));
        }
        if let Some(v) = self.autocrlf {
            out.push_str(&format!("\tautocrlf = {v}\n"));
        }
        if let Some(v) = self.eol {
            out.push_str(&format!("\teol = {v}\n"));
        }
        if needs_v1 {
            out.push_str("[extensions]\n");
            if let Some(v) = self.objectformat {
                out.push_str(&format!("\tobjectFormat = {v}\n"));
            }
            if let Some(v) = self.refstorage {
                out.push_str(&format!("\trefStorage = {v}\n"));
            }
        }
        out
    }
}

/// Fail-closed Git config scanner checking `.git/config`, `commondir/config`,
/// and `config.worktree` before any `git` process is spawned.
pub fn scan_git_config_bytes(bytes: &[u8]) -> Result<(), GitOpError> {
    scan_git_config_bytes_with_summary(bytes).map(|_| ())
}

fn scan_git_config_bytes_with_summary(bytes: &[u8]) -> Result<SafeGitConfigSummary, GitOpError> {
    if bytes.len() > GIT_CONFIG_SCAN_MAX_BYTES || bytes.contains(&0) {
        return Err(GitOpError::GitConfigForbidden);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| GitOpError::GitConfigForbidden)?;
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut current_section: Option<String> = None;
    let mut summary = SafeGitConfigSummary::default();

    while i < len {
        // Skip whitespace and newlines.
        while i < len && matches!(chars[i], ' ' | '\t' | '\r' | '\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Comments run to end of line.
        if matches!(chars[i], '#' | ';') {
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Section header: `[section]`, `[section "subsection"]`, or `[section.subsection]`.
        if chars[i] == '[' {
            i += 1;
            let mut section_name = String::new();
            while i < len && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '-' | '_')) {
                section_name.push(chars[i].to_ascii_lowercase());
                i += 1;
            }
            if section_name.is_empty() {
                return Err(GitOpError::GitConfigForbidden);
            }
            // Optional legacy `.subsection` or whitespace + `"subsection"`.
            if i < len && chars[i] == '.' {
                i += 1;
                while i < len && chars[i] != ']' && chars[i] != '\n' {
                    if chars[i] == '\\' {
                        return Err(GitOpError::GitConfigForbidden);
                    }
                    i += 1;
                }
            } else {
                while i < len && matches!(chars[i], ' ' | '\t') {
                    i += 1;
                }
                if i < len && chars[i] == '"' {
                    i += 1;
                    let mut closed = false;
                    while i < len {
                        if chars[i] == '\n' {
                            return Err(GitOpError::GitConfigForbidden);
                        }
                        if chars[i] == '\\' {
                            i += 1;
                            if i >= len || chars[i] == '\n' {
                                return Err(GitOpError::GitConfigForbidden);
                            }
                            i += 1;
                            continue;
                        }
                        if chars[i] == '"' {
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return Err(GitOpError::GitConfigForbidden);
                    }
                    while i < len && matches!(chars[i], ' ' | '\t') {
                        i += 1;
                    }
                }
            }
            if i >= len || chars[i] != ']' {
                return Err(GitOpError::GitConfigForbidden);
            }
            i += 1;
            if is_forbidden_config_section(&section_name) {
                return Err(GitOpError::GitConfigForbidden);
            }
            current_section = Some(section_name);
            // Note: Git allows a key=value entry on the SAME line right after `]`,
            // so we intentionally do NOT skip to `\n` here.
            continue;
        }

        // Variable entry must belong to a section.
        let Some(section) = current_section.as_deref() else {
            return Err(GitOpError::GitConfigForbidden);
        };
        if !chars[i].is_ascii_alphabetic() {
            return Err(GitOpError::GitConfigForbidden);
        }
        let mut key = String::new();
        while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
            key.push(chars[i].to_ascii_lowercase());
            i += 1;
        }
        while i < len && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        let value = if i < len && chars[i] == '=' {
            i += 1;
            parse_git_config_value(&chars, &mut i)?
        } else if i >= len || matches!(chars[i], '\r' | '\n' | '#' | ';') {
            // Bare key without `=` means boolean true in Git config.
            if i < len && matches!(chars[i], '#' | ';') {
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
            }
            "true".to_owned()
        } else {
            // Unexpected syntax in variable declaration: fail closed.
            return Err(GitOpError::GitConfigForbidden);
        };

        if is_forbidden_config_entry(section, &key, &value) {
            return Err(GitOpError::GitConfigForbidden);
        }
        summary.record_safe_key(section, &key, &value);
    }

    Ok(summary)
}

fn parse_git_config_value(chars: &[char], i: &mut usize) -> Result<String, GitOpError> {
    let len = chars.len();
    let mut raw = String::new();
    let mut in_quotes = false;
    while *i < len {
        let ch = chars[*i];
        if !in_quotes {
            if matches!(ch, '\n' | '\r') {
                break;
            }
            if matches!(ch, '#' | ';') {
                while *i < len && chars[*i] != '\n' {
                    *i += 1;
                }
                break;
            }
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            *i += 1;
            continue;
        }
        if ch == '\\' {
            *i += 1;
            if *i >= len {
                return Err(GitOpError::GitConfigForbidden);
            }
            match chars[*i] {
                '\n' => {
                    *i += 1;
                    continue;
                }
                '\r' if *i + 1 < len && chars[*i + 1] == '\n' => {
                    *i += 2;
                    continue;
                }
                'n' => raw.push('\n'),
                't' => raw.push('\t'),
                'b' => raw.push('\x08'),
                '"' => raw.push('"'),
                '\\' => raw.push('\\'),
                _ => return Err(GitOpError::GitConfigForbidden),
            }
            *i += 1;
            continue;
        }
        if in_quotes && ch == '\n' {
            return Err(GitOpError::GitConfigForbidden);
        }
        raw.push(ch);
        *i += 1;
    }
    if in_quotes {
        return Err(GitOpError::GitConfigForbidden);
    }
    Ok(raw.trim().to_owned())
}

fn is_forbidden_config_section(section: &str) -> bool {
    matches!(
        section,
        "include"
            | "includeif"
            | "filter"
            | "credential"
            | "alias"
            | "pager"
            | "difftool"
            | "mergetool"
            | "uploadpack"
            | "receive"
    )
}

fn is_forbidden_config_entry(section: &str, key: &str, value: &str) -> bool {
    match (section, key) {
        (
            "core",
            "fsmonitor" | "hookspath" | "pager" | "sshcommand" | "editor" | "askpass" | "gitproxy"
            | "attributesfile" | "excludesfile" | "worktree",
        ) => true,
        ("core", "bare") => !matches!(
            value.to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off" | ""
        ),
        ("diff", "external" | "textconv" | "command" | "cachetextconv") => true,
        ("merge", "driver") => true,
        ("gpg", "program") => true,
        ("sequence", "editor") => true,
        ("remote", "uploadpack" | "receivepack" | "proxy") => true,
        ("submodule", "update") => value.trim_start().starts_with('!'),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux_git::binding::PatchWorkspace;

#[cfg(target_os = "linux")]
mod linux_git {
    pub(super) mod binding;
    mod candidate;
    mod commit;
    mod create;
    mod push;
    mod release;
    mod resources;
    use super::*;
    use std::ffi::{CStr, CString, OsString};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    const OPEN_FLAGS_FILE: libc::c_int =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    const OPEN_FLAGS_DIR: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // Linux `FICLONE` (`_IOW(0x94, 9, int)`): copy-on-write reflink when supported by
    // the filesystem; never uses hardlinks (which would expose in-place writes).
    const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

    pub(super) fn ficlone_file(
        dst_fd: BorrowedFd<'_>,
        src_fd: BorrowedFd<'_>,
    ) -> std::io::Result<()> {
        // SAFETY: Both file descriptors are live for the duration of the ioctl.
        if unsafe { libc::ioctl(dst_fd.as_raw_fd(), FICLONE, src_fd.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Snapshot of a scanned regular file (or confirmed absence) retained across
    /// the Git request lifetime so pre-exec and post-exec checks detect any
    /// creation, rename replacement, symlink swap, or in-place modification.
    enum ScannedFileSnapshot {
        Absent,
        Present {
            _fd: OwnedFd,
            dev: u64,
            ino: u64,
            sha256: [u8; 32],
        },
    }

    struct LinkedWorktreeProof {
        dot_git_sha256: [u8; 32],
        worktree_name: OsString,
        commondir_ptr: ScannedFileSnapshot,
        back_gitdir_ptr: ScannedFileSnapshot,
    }

    /// Per-request private `0700` snapshot `GIT_DIR` containing `0400` sanitized
    /// `config`, `0400` private copies (via CoW `FICLONE` or streaming copy, never
    /// hardlinks or symlinks) of every leaf file Git reads (`HEAD`, `index`,
    /// `packed-refs`, `info/exclude`, `refs/**`, `reftable/**`, `objects/pack/*`,
    /// `objects/00..ff/*`), an empty `0500` `objects/info/` directory (structurally
    /// blocking `alternates` and `http-alternates`), and an empty `0500` `hooks/`
    /// directory.
    ///
    /// Security boundary:
    /// - `git` inherits ONLY `shadow_fd` (>= 3) via `--git-dir=/proc/self/fd/<shadow_fd>`
    ///   and runs in `fchdir(ws_child_fd)` (`--work-tree=.`), with ZERO symlinks in
    ///   `shadow` and ZERO FD or path referencing the repository's mutable `.git/` or
    ///   `commondir/`. Post-snapshot mutations or symlink swaps under the repo's
    ///   `config`, `config.worktree`, `objects/info/alternates`, `objects/00..ff/*`,
    ///   `objects/pack/*`, `refs/**`, `reftable/**`, `index`, or `packed-refs` cannot
    ///   cause `git` to execute external commands or read external objects/metadata.
    /// - `0700`/`0400` permissions enforce cross-UID isolation; they do NOT claim
    ///   immutability against a malicious process running under the same effective UID
    ///   that directly targets the Daemon's own private temp directory or `/proc/<pid>`.
    pub(super) struct ShadowGitDir {
        pub(super) path: PathBuf,
        shadow_fd: OwnedFd,
    }

    impl Drop for ShadowGitDir {
        fn drop(&mut self) {
            cleanup_shadow_dir(&self.path);
        }
    }

    fn cleanup_shadow_dir(path: &Path) {
        // Restore write bits on our own empty 0500 directories before recursive removal.
        for rel in [
            "objects/info",
            "hooks",
            "common/objects/info",
            "common/hooks",
        ] {
            let _ = std::fs::set_permissions(
                path.join(rel),
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            );
        }
        let _ = std::fs::remove_dir_all(path);
    }

    pub struct ValidatedGitRepo<S = ShadowGitDir> {
        pub workspace_canonical: PathBuf,
        pub gitdir_canonical: PathBuf,
        pub commondir_canonical: PathBuf,
        pub is_worktree: bool,
        workspace_pinned: PinnedAllowedRoot,
        metadata_pinned: PinnedAllowedRoot,
        commondir_pinned: PinnedAllowedRoot,
        workspace_fd: OwnedFd,
        workspace_watch: WorkspaceWatch,
        workspace_dev: u64,
        workspace_ino: u64,
        gitdir_fd: OwnedFd,
        gitdir_dev: u64,
        gitdir_ino: u64,
        commondir_fd: OwnedFd,
        commondir_dev: u64,
        commondir_ino: u64,
        dot_git_dev: u64,
        dot_git_ino: u64,
        worktree_proof: Option<LinkedWorktreeProof>,
        commondir_config: ScannedFileSnapshot,
        commondir_worktree_config: ScannedFileSnapshot,
        gitdir_config: ScannedFileSnapshot,
        gitdir_worktree_config: ScannedFileSnapshot,
        shadow: S,
    }

    /// Keep one event queue for the entire request, including all Git subprocesses.
    /// Never drain it: a move remains relevant even after the directory returns.
    struct WorkspaceWatch(OwnedFd);

    impl WorkspaceWatch {
        fn start(
            workspace: BorrowedFd<'_>,
            path: &Path,
            deadline: Instant,
            cancelled: &AtomicBool,
        ) -> Result<Self, GitOpError> {
            // SAFETY: no pointers, and a successful call returns a fresh descriptor.
            let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if raw < 0 {
                return Err(GitOpError::GitFailed);
            }
            // SAFETY: ownership of this new descriptor is transferred exactly once.
            let queue = Self(unsafe { OwnedFd::from_raw_fd(raw) });
            let mut dir = dup_cloexec_min3(workspace)?;
            // Ascend from the pinned inode, never opening an ancestor by its pathname.
            // Watch before stepping up. The process root itself cannot be renamed.
            for _ in path.ancestors().skip(1) {
                if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return Err(GitOpError::Timeout);
                }
                let link = CString::new(format!("/proc/self/fd/{}", dir.as_raw_fd()))
                    .expect("numeric descriptor");
                // SAFETY: both descriptors and the NUL-terminated name remain live.
                let wd = unsafe {
                    libc::inotify_add_watch(
                        queue.0.as_raw_fd(),
                        link.as_ptr(),
                        libc::IN_ONLYDIR | libc::IN_MOVE_SELF | libc::IN_DELETE_SELF,
                    )
                };
                if wd < 0 {
                    return Err(GitOpError::GitFailed);
                }
                // SAFETY: the parent name is static and dir is still open.
                let parent = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        c"..".as_ptr(),
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if parent < 0 {
                    return Err(GitOpError::InvalidDirectory);
                }
                // SAFETY: openat returned a new descriptor, owned only by dir.
                dir = unsafe { OwnedFd::from_raw_fd(parent) };
            }
            Ok(queue)
        }

        fn poll_fd(&self) -> libc::pollfd {
            libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }
        }

        fn verify(&self) -> Result<(), GitOpError> {
            let mut fd = self.poll_fd();
            // SAFETY: fd is a single writable pollfd backed by a live descriptor.
            match unsafe { libc::poll(&mut fd, 1, 0) } {
                0 => Ok(()),
                -1 => Err(GitOpError::GitFailed),
                // Also reject lost watches, queue overflow and unmount notifications.
                _ => Err(GitOpError::InvalidDirectory),
            }
        }
    }

    impl<S> ValidatedGitRepo<S> {
        /// Re-verify every pinned root, path component from pinned root to
        /// workspace/gitdir/commondir, worktree bidirectional metadata, and all
        /// scanned config file inodes + SHA-256 digests before/after `git` runs.
        pub fn reverify_before_exec(&self, cancelled: &AtomicBool) -> Result<(), GitOpError> {
            // 1. Re-walk workspace path from pinned allow-root (NOFOLLOW + st_dev)
            // and verify the path still resolves to the exact validated workspace inode.
            let (_ws_live_fd, ws_live_st) = open_dir_under_single_pinned(
                &self.workspace_canonical,
                &self.workspace_pinned,
                GitOpError::InvalidDirectory,
                cancelled,
            )?;
            if ws_live_st.st_dev != self.workspace_dev || ws_live_st.st_ino != self.workspace_ino {
                return Err(GitOpError::InvalidDirectory);
            }

            // 2. Re-walk gitdir and commondir from their pinned metadata roots and
            // confirm neither directory nor any ancestor was swapped or symlinked.
            let (_gd_live_fd, gd_live_st) = open_dir_under_single_pinned(
                &self.gitdir_canonical,
                &self.metadata_pinned,
                GitOpError::GitMetadataOutsideRoot,
                cancelled,
            )?;
            if gd_live_st.st_dev != self.gitdir_dev || gd_live_st.st_ino != self.gitdir_ino {
                return Err(GitOpError::GitMetadataOutsideRoot);
            }
            let (_cd_live_fd, cd_live_st) = open_dir_under_single_pinned(
                &self.commondir_canonical,
                &self.commondir_pinned,
                GitOpError::GitMetadataOutsideRoot,
                cancelled,
            )?;
            if cd_live_st.st_dev != self.commondir_dev || cd_live_st.st_ino != self.commondir_ino {
                return Err(GitOpError::GitMetadataOutsideRoot);
            }

            // 3. Re-verify workspace/.git inode and linked worktree bidirectional proofs.
            let dot_git = CString::new(".git").expect("static .git has no NUL");
            let st = fstatat_nofollow(self.workspace_fd.as_fd(), &dot_git)?;
            if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return Err(GitOpError::SymlinkNotAllowed);
            }
            if st.st_dev != self.dot_git_dev || st.st_ino != self.dot_git_ino {
                return Err(GitOpError::GitMetadataOutsideRoot);
            }
            if let Some(proof) = &self.worktree_proof {
                if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                let (_fd, dot_git_bytes, dot_git_open_st) = openat_reg_read_bounded_keep_fd(
                    self.workspace_fd.as_fd(),
                    &dot_git,
                    self.workspace_pinned.dev(),
                    MAX_POINTER_FILE_BYTES,
                    GitOpError::InvalidGitMetadata,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                if dot_git_open_st.st_dev != self.dot_git_dev
                    || dot_git_open_st.st_ino != self.dot_git_ino
                    || sha256_bytes(&dot_git_bytes) != proof.dot_git_sha256
                {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                // Re-verify `commondir/worktrees/<name>` still points to `gitdir_fd` inode.
                let wt_dir_c = CString::new("worktrees").expect("static");
                let (wt_parent_fd, _) = openat_dir_same_dev(
                    self.commondir_fd.as_fd(),
                    &wt_dir_c,
                    self.commondir_pinned.dev(),
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                let wt_name_c = CString::new(proof.worktree_name.as_bytes())
                    .map_err(|_| GitOpError::GitMetadataOutsideRoot)?;
                let (_wt_fd, wt_st) = openat_dir_same_dev(
                    wt_parent_fd.as_fd(),
                    &wt_name_c,
                    self.commondir_pinned.dev(),
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                if wt_st.st_dev != self.gitdir_dev || wt_st.st_ino != self.gitdir_ino {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                verify_file_snapshot(
                    self.gitdir_fd.as_fd(),
                    "commondir",
                    self.metadata_pinned.dev(),
                    MAX_POINTER_FILE_BYTES,
                    &proof.commondir_ptr,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                verify_file_snapshot(
                    self.gitdir_fd.as_fd(),
                    "gitdir",
                    self.metadata_pinned.dev(),
                    MAX_POINTER_FILE_BYTES,
                    &proof.back_gitdir_ptr,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
            } else {
                if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                let commondir_name = CString::new("commondir").expect("static");
                if let Some(cm_st) = fstatat_optional(self.gitdir_fd.as_fd(), &commondir_name)? {
                    if (cm_st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                        return Err(GitOpError::SymlinkNotAllowed);
                    }
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
            }

            // 4. Re-verify HEAD, objects, no alternates, and no symlinked info files.
            let head_name = CString::new("HEAD").expect("static");
            match fstatat_optional(self.gitdir_fd.as_fd(), &head_name)? {
                Some(h_st) if (h_st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                    return Err(GitOpError::SymlinkNotAllowed);
                }
                Some(h_st) if (h_st.st_mode & libc::S_IFMT) == libc::S_IFREG => {
                    if h_st.st_nlink != 1 {
                        return Err(GitOpError::GitMetadataOutsideRoot);
                    }
                }
                _ => return Err(GitOpError::InvalidGitMetadata),
            }
            verify_no_alternates_or_symlink_meta(
                self.commondir_fd.as_fd(),
                self.commondir_dev,
                true,
            )?;
            if self.is_worktree {
                verify_no_alternates_or_symlink_meta(
                    self.gitdir_fd.as_fd(),
                    self.gitdir_dev,
                    false,
                )?;
            }

            // 5. Re-verify all four scanned config slots (inode + SHA-256 or confirmed absence).
            verify_file_snapshot(
                self.commondir_fd.as_fd(),
                "config",
                self.commondir_dev,
                GIT_CONFIG_SCAN_MAX_BYTES,
                &self.commondir_config,
                GitOpError::GitConfigForbidden,
            )?;
            verify_file_snapshot(
                self.commondir_fd.as_fd(),
                "config.worktree",
                self.commondir_dev,
                GIT_CONFIG_SCAN_MAX_BYTES,
                &self.commondir_worktree_config,
                GitOpError::GitConfigForbidden,
            )?;
            verify_file_snapshot(
                self.gitdir_fd.as_fd(),
                "config",
                self.gitdir_dev,
                GIT_CONFIG_SCAN_MAX_BYTES,
                &self.gitdir_config,
                GitOpError::GitConfigForbidden,
            )?;
            verify_file_snapshot(
                self.gitdir_fd.as_fd(),
                "config.worktree",
                self.gitdir_dev,
                GIT_CONFIG_SCAN_MAX_BYTES,
                &self.gitdir_worktree_config,
                GitOpError::GitConfigForbidden,
            )?;
            self.workspace_watch.verify()
        }
    }

    fn map_errno(errno: libc::c_int) -> GitOpError {
        match errno {
            libc::ELOOP => GitOpError::SymlinkNotAllowed,
            libc::EACCES | libc::EPERM => GitOpError::PermissionDenied,
            _ => GitOpError::InvalidGitMetadata,
        }
    }

    fn fstat_fd(fd: BorrowedFd<'_>) -> Result<libc::stat, GitOpError> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err));
        }
        Ok(st)
    }

    fn fstatat_nofollow(dir_fd: BorrowedFd<'_>, name: &CStr) -> Result<libc::stat, GitOpError> {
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
            return Err(map_errno(err));
        }
        Ok(st)
    }

    fn fstatat_optional(
        dir_fd: BorrowedFd<'_>,
        name: &CStr,
    ) -> Result<Option<libc::stat>, GitOpError> {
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
            if err == libc::ENOENT {
                return Ok(None);
            }
            return Err(map_errno(err));
        }
        Ok(Some(st))
    }

    /// Duplicate `fd` to the lowest unused descriptor >= 3 with `O_CLOEXEC`,
    /// ensuring inherited child FDs never collide with stdin/stdout/stderr (0..2)
    /// even when the Daemon runs with closed standard descriptors.
    pub(super) fn dup_cloexec_min3(fd: BorrowedFd<'_>) -> Result<OwnedFd, GitOpError> {
        let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err));
        }
        debug_assert!(raw >= 3);
        // SAFETY: `raw` is a newly created valid FD owned exclusively here.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn write_shadow_readonly_file(
        dir_fd: BorrowedFd<'_>,
        name: &str,
        bytes: &[u8],
        budget: &mut ShadowCopyBudget<'_>,
    ) -> Result<(), GitOpError> {
        budget.check_time()?;
        let len_u64 = u64::try_from(bytes.len()).map_err(|_| GitOpError::GitFailed)?;
        if len_u64 > budget.bytes_remaining {
            return Err(GitOpError::GitFailed);
        }
        let c_name = CString::new(name).map_err(|_| GitOpError::GitFailed)?;
        let raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o400 as libc::mode_t,
            )
        };
        if raw < 0 {
            return Err(GitOpError::GitFailed);
        }
        // SAFETY: `raw` is a newly opened exclusively owned file FD.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        budget.reserve_file()?;
        budget.consume_bytes(len_u64)?;
        let mut written = 0usize;
        while written < bytes.len() {
            budget.check_time()?;
            let n = unsafe {
                libc::write(
                    fd.as_raw_fd(),
                    bytes[written..].as_ptr().cast::<libc::c_void>(),
                    bytes.len() - written,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                return Err(GitOpError::GitFailed);
            }
            written += n as usize;
        }
        let dst_st = fstat_fd(fd.as_fd())?;
        let actual_dst_size = u64::try_from(dst_st.st_size).map_err(|_| GitOpError::GitFailed)?;
        if actual_dst_size > len_u64 {
            budget.consume_bytes(actual_dst_size - len_u64)?;
        }
        Ok(())
    }

    fn mkdirat_checked_or_open(
        dir_fd: BorrowedFd<'_>,
        name: &CStr,
        mode: libc::mode_t,
        exist_ok: bool,
    ) -> Result<OwnedFd, GitOpError> {
        if unsafe { libc::mkdirat(dir_fd.as_raw_fd(), name.as_ptr(), mode) } != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if !(exist_ok && err == libc::EEXIST) {
                return Err(GitOpError::GitFailed);
            }
        }
        let raw = unsafe { libc::openat(dir_fd.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_DIR) };
        if raw < 0 {
            return Err(GitOpError::GitFailed);
        }
        // SAFETY: `raw` is a newly created valid directory FD.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // Ensure exact requested mode regardless of process umask.
        if unsafe { libc::fchmod(fd.as_raw_fd(), mode) } != 0 {
            return Err(GitOpError::GitFailed);
        }
        Ok(fd)
    }

    fn mkdirat_checked(
        dir_fd: BorrowedFd<'_>,
        name: &str,
        mode: libc::mode_t,
    ) -> Result<OwnedFd, GitOpError> {
        let c_name = CString::new(name).map_err(|_| GitOpError::GitFailed)?;
        mkdirat_checked_or_open(dir_fd, &c_name, mode, false)
    }

    #[cfg(test)]
    pub(super) type FicloneTestHook =
        Arc<dyn Fn(BorrowedFd<'_>, BorrowedFd<'_>) -> bool + Send + Sync>;

    pub(super) struct ShadowCopyBudget<'a> {
        pub(super) bytes_remaining: u64,
        pub(super) files_remaining: usize,
        deadline: Instant,
        cancelled: &'a AtomicBool,
        #[cfg(test)]
        ficlone_override: Option<FicloneTestHook>,
    }

    impl<'a> ShadowCopyBudget<'a> {
        fn new(deadline: Instant, cancelled: &'a AtomicBool) -> Self {
            Self::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                cancelled,
            )
        }

        pub(super) fn with_limits(
            max_bytes: u64,
            max_files: usize,
            deadline: Instant,
            cancelled: &'a AtomicBool,
        ) -> Self {
            Self {
                bytes_remaining: max_bytes,
                files_remaining: max_files,
                deadline,
                cancelled,
                #[cfg(test)]
                ficlone_override: None,
            }
        }

        #[cfg(test)]
        pub(super) fn with_ficlone_override(mut self, hook: FicloneTestHook) -> Self {
            self.ficlone_override = Some(hook);
            self
        }

        fn try_ficlone(&self, dst_fd: BorrowedFd<'_>, src_fd: BorrowedFd<'_>) -> bool {
            #[cfg(test)]
            if let Some(hook) = &self.ficlone_override {
                return hook(dst_fd, src_fd);
            }
            ficlone_file(dst_fd, src_fd).is_ok()
        }

        fn check_time(&self) -> Result<(), GitOpError> {
            if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
                return Err(GitOpError::Timeout);
            }
            Ok(())
        }

        fn reserve_file(&mut self) -> Result<(), GitOpError> {
            self.check_time()?;
            if self.files_remaining == 0 {
                return Err(GitOpError::GitFailed);
            }
            self.files_remaining -= 1;
            Ok(())
        }

        fn consume_bytes(&mut self, count: u64) -> Result<(), GitOpError> {
            if count > self.bytes_remaining {
                return Err(GitOpError::GitFailed);
            }
            self.bytes_remaining -= count;
            Ok(())
        }
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    fn open_dir_stream(dir_fd: BorrowedFd<'_>) -> Result<DirGuard, GitOpError> {
        let dup_fd = dup_cloexec_min3(dir_fd)?;
        let raw = std::os::fd::IntoRawFd::into_raw_fd(dup_fd);
        // SAFETY: `fdopendir` takes ownership of `raw` on non-null return.
        let dir_ptr = unsafe { libc::fdopendir(raw) };
        if dir_ptr.is_null() {
            unsafe {
                let _ = OwnedFd::from_raw_fd(raw);
            }
            return Err(GitOpError::InvalidGitMetadata);
        }
        Ok(DirGuard(dir_ptr))
    }

    /// Snapshot-copy a verified regular file (opened via `O_NOFOLLOW`, verified `S_IFREG`,
    /// `st_dev == expected_dev`, and `st_nlink == 1` to fail closed on hardlinks pointing
    /// outside allowed roots) into `dst_dir_fd` with mode `0400`, trying Linux
    /// copy-on-write `FICLONE` first and falling back to bounded streaming copy.
    /// Never uses hardlinks or symlinks.
    fn snapshot_copy_file(
        src_dir_fd: BorrowedFd<'_>,
        dst_dir_fd: BorrowedFd<'_>,
        name: &CStr,
        expected_dev: u64,
        budget: &mut ShadowCopyBudget<'_>,
        exist_ok: bool,
    ) -> Result<(), GitOpError> {
        budget.check_time()?;
        let pre = fstatat_nofollow(src_dir_fd, name)?;
        match pre.st_mode & libc::S_IFMT {
            libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
            libc::S_IFREG => {}
            _ => return Err(GitOpError::InvalidGitMetadata),
        }
        if pre.st_nlink != 1 {
            return Err(GitOpError::GitMetadataOutsideRoot);
        }
        let raw_src =
            unsafe { libc::openat(src_dir_fd.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_FILE) };
        if raw_src < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err));
        }
        // SAFETY: `raw_src` is a newly opened exclusively owned file FD.
        let src_fd = unsafe { OwnedFd::from_raw_fd(raw_src) };
        let st = fstat_fd(src_fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(GitOpError::InvalidGitMetadata);
        }
        if st.st_dev != expected_dev || st.st_nlink != 1 {
            return Err(GitOpError::GitMetadataOutsideRoot);
        }
        let expected_size =
            u64::try_from(st.st_size).map_err(|_| GitOpError::InvalidGitMetadata)?;
        if expected_size > budget.bytes_remaining {
            return Err(GitOpError::GitFailed);
        }

        let raw_dst = unsafe {
            libc::openat(
                dst_dir_fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o400 as libc::mode_t,
            )
        };
        if raw_dst < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if exist_ok && err == libc::EEXIST {
                return Ok(());
            }
            return Err(GitOpError::GitFailed);
        }
        // SAFETY: `raw_dst` is a newly opened exclusively owned file FD.
        let dst_fd = unsafe { OwnedFd::from_raw_fd(raw_dst) };
        budget.reserve_file()?;

        let preserve_times = |fd: BorrowedFd<'_>| -> Result<(), GitOpError> {
            let times = [
                libc::timespec {
                    tv_sec: st.st_atime,
                    tv_nsec: st.st_atime_nsec,
                },
                libc::timespec {
                    tv_sec: st.st_mtime,
                    tv_nsec: st.st_mtime_nsec,
                },
            ];
            if unsafe { libc::futimens(fd.as_raw_fd(), times.as_ptr()) } != 0 {
                return Err(GitOpError::GitFailed);
            }
            Ok(())
        };

        // Try copy-on-write reflink (`FICLONE`) first; on unsupported filesystems or
        // cross-device copies, fall back to bounded streaming copy. Always bill against
        // the actual destination FD `fstat` size so concurrent source growth during
        // `FICLONE` can never bypass the snapshot byte budget.
        // The worker retains the snapshot and its concurrency permit while ioctl blocks.
        budget.check_time()?;
        let cloned = budget.try_ficlone(dst_fd.as_fd(), src_fd.as_fd());
        budget.check_time()?;
        if cloned {
            let dst_st = fstat_fd(dst_fd.as_fd())?;
            if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(GitOpError::GitFailed);
            }
            let actual_dst_size =
                u64::try_from(dst_st.st_size).map_err(|_| GitOpError::GitFailed)?;
            budget.consume_bytes(actual_dst_size)?;
            if fstat_fd(src_fd.as_fd())?.st_nlink != 1 {
                return Err(GitOpError::GitMetadataOutsideRoot);
            }
            preserve_times(dst_fd.as_fd())?;
            return Ok(());
        }

        let mut buf = [0u8; 64 * 1024];
        let mut streamed_bytes: u64 = 0;
        loop {
            budget.check_time()?;
            let n = unsafe {
                libc::read(
                    src_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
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
                return Err(map_errno(err));
            }
            let read_len = n as usize;
            let read_u64 = read_len as u64;
            budget.consume_bytes(read_u64)?;
            streamed_bytes = streamed_bytes.saturating_add(read_u64);
            let mut written = 0usize;
            while written < read_len {
                let w = unsafe {
                    libc::write(
                        dst_fd.as_raw_fd(),
                        buf[written..read_len].as_ptr().cast::<libc::c_void>(),
                        read_len - written,
                    )
                };
                if w < 0 {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EINTR {
                        continue;
                    }
                    return Err(GitOpError::GitFailed);
                }
                written += w as usize;
            }
        }
        budget.check_time()?;
        let dst_st = fstat_fd(dst_fd.as_fd())?;
        let actual_dst_size = u64::try_from(dst_st.st_size).map_err(|_| GitOpError::GitFailed)?;
        if actual_dst_size > streamed_bytes {
            budget.consume_bytes(actual_dst_size - streamed_bytes)?;
        }
        if fstat_fd(src_fd.as_fd())?.st_nlink != 1 {
            return Err(GitOpError::GitMetadataOutsideRoot);
        }
        preserve_times(dst_fd.as_fd())?;
        Ok(())
    }

    fn is_valid_pack_leaf(name: &[u8]) -> bool {
        name == b"multi-pack-index"
            || name.ends_with(b".pack")
            || name.ends_with(b".idx")
            || name.ends_with(b".rev")
            || name.ends_with(b".bitmap")
            || name.ends_with(b".mtimes")
    }

    fn is_valid_loose_object_leaf(name: &[u8]) -> bool {
        (name.len() == 38 || name.len() == 62)
            && name.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn snapshot_dir_tree(
        src_dir_fd: BorrowedFd<'_>,
        dst_dir_fd: BorrowedFd<'_>,
        expected_dev: u64,
        depth: usize,
        budget: &mut ShadowCopyBudget<'_>,
        exist_ok: bool,
    ) -> Result<(), GitOpError> {
        if depth > MAX_SHADOW_REF_DEPTH {
            return Err(GitOpError::InvalidGitMetadata);
        }
        budget.check_time()?;
        let dir_guard = open_dir_stream(src_dir_fd)?;
        loop {
            budget.check_time()?;
            unsafe {
                *libc::__errno_location() = 0;
            }
            let ent = unsafe { libc::readdir(dir_guard.0) };
            if ent.is_null() {
                let err = unsafe { *libc::__errno_location() };
                if err != 0 {
                    return Err(map_errno(err));
                }
                break;
            }
            let raw_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = raw_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let st = fstatat_nofollow(src_dir_fd, raw_name)?;
            match st.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                libc::S_IFDIR => {
                    let (child_src, _) = openat_dir_same_dev(
                        src_dir_fd,
                        raw_name,
                        expected_dev,
                        GitOpError::GitMetadataOutsideRoot,
                    )?;
                    let child_dst = mkdirat_checked_or_open(dst_dir_fd, raw_name, 0o700, exist_ok)?;
                    snapshot_dir_tree(
                        child_src.as_fd(),
                        child_dst.as_fd(),
                        expected_dev,
                        depth + 1,
                        budget,
                        exist_ok,
                    )?;
                }
                libc::S_IFREG => {
                    snapshot_copy_file(
                        src_dir_fd,
                        dst_dir_fd,
                        raw_name,
                        expected_dev,
                        budget,
                        exist_ok,
                    )?;
                }
                _ => return Err(GitOpError::InvalidGitMetadata),
            }
        }
        Ok(())
    }

    fn snapshot_objects_dir(
        src_objects_fd: BorrowedFd<'_>,
        dst_objects_fd: BorrowedFd<'_>,
        expected_dev: u64,
        budget: &mut ShadowCopyBudget<'_>,
    ) -> Result<(), GitOpError> {
        // Always create an EMPTY 0500 `objects/info/` directory inside the private snapshot,
        // structurally blocking `objects/info/alternates` and `objects/info/http-alternates`.
        let _shadow_objects_info = mkdirat_checked(dst_objects_fd, "info", 0o500)?;
        let dir_guard = open_dir_stream(src_objects_fd)?;
        loop {
            budget.check_time()?;
            unsafe {
                *libc::__errno_location() = 0;
            }
            let ent = unsafe { libc::readdir(dir_guard.0) };
            if ent.is_null() {
                let err = unsafe { *libc::__errno_location() };
                if err != 0 {
                    return Err(map_errno(err));
                }
                break;
            }
            let raw_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = raw_name.to_bytes();
            if bytes == b"." || bytes == b".." || bytes == b"info" {
                continue;
            }
            let st = fstatat_nofollow(src_objects_fd, raw_name)?;
            if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return Err(GitOpError::SymlinkNotAllowed);
            }
            let is_pack = bytes == b"pack";
            let is_hex_fanout =
                bytes.len() == 2 && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !is_pack && !is_hex_fanout {
                continue;
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                return Err(GitOpError::InvalidGitMetadata);
            }
            let (child_src, _) = openat_dir_same_dev(
                src_objects_fd,
                raw_name,
                expected_dev,
                GitOpError::GitMetadataOutsideRoot,
            )?;
            let child_dst = mkdirat_checked_or_open(dst_objects_fd, raw_name, 0o700, false)?;
            let sub_guard = open_dir_stream(child_src.as_fd())?;
            loop {
                budget.check_time()?;
                unsafe {
                    *libc::__errno_location() = 0;
                }
                let sub_ent = unsafe { libc::readdir(sub_guard.0) };
                if sub_ent.is_null() {
                    let err = unsafe { *libc::__errno_location() };
                    if err != 0 {
                        return Err(map_errno(err));
                    }
                    break;
                }
                let leaf_name = unsafe { CStr::from_ptr((*sub_ent).d_name.as_ptr()) };
                let leaf_bytes = leaf_name.to_bytes();
                if leaf_bytes == b"." || leaf_bytes == b".." {
                    continue;
                }
                let leaf_st = fstatat_nofollow(child_src.as_fd(), leaf_name)?;
                match leaf_st.st_mode & libc::S_IFMT {
                    libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                    libc::S_IFREG => {
                        if leaf_st.st_nlink != 1 {
                            return Err(GitOpError::GitMetadataOutsideRoot);
                        }
                        let should_copy = if is_pack {
                            is_valid_pack_leaf(leaf_bytes)
                        } else {
                            is_valid_loose_object_leaf(leaf_bytes)
                        };
                        if should_copy {
                            snapshot_copy_file(
                                child_src.as_fd(),
                                child_dst.as_fd(),
                                leaf_name,
                                expected_dev,
                                budget,
                                false,
                            )?;
                        }
                    }
                    _ => return Err(GitOpError::InvalidGitMetadata),
                }
            }
        }
        Ok(())
    }

    fn populate_common_shadow_entries(
        dst_fd: BorrowedFd<'_>,
        commondir_fd: BorrowedFd<'_>,
        commondir_dev: u64,
        safe_config: &SafeGitConfigSummary,
        budget: &mut ShadowCopyBudget<'_>,
    ) -> Result<(), GitOpError> {
        // 1. Sanitized 0400 config synthesized strictly from whitelisted keys.
        let rendered_cfg = safe_config.render_shadow_config();
        write_shadow_readonly_file(dst_fd, "config", rendered_cfg.as_bytes(), budget)?;

        // 2. Optional snapshot copy of `packed-refs`.
        let packed_refs_c = CString::new("packed-refs").expect("static");
        if fstatat_optional(commondir_fd, &packed_refs_c)?.is_some() {
            snapshot_copy_file(
                commondir_fd,
                dst_fd,
                &packed_refs_c,
                commondir_dev,
                budget,
                false,
            )?;
        }

        // 3. Optional recursive snapshot copy of `refs/`.
        let refs_c = CString::new("refs").expect("static");
        if fstatat_optional(commondir_fd, &refs_c)?.is_some() {
            let (src_refs, _) = openat_dir_same_dev(
                commondir_fd,
                &refs_c,
                commondir_dev,
                GitOpError::GitMetadataOutsideRoot,
            )?;
            let dst_refs = mkdirat_checked(dst_fd, "refs", 0o700)?;
            snapshot_dir_tree(
                src_refs.as_fd(),
                dst_refs.as_fd(),
                commondir_dev,
                0,
                budget,
                false,
            )?;
        }

        // 4. Optional recursive snapshot copy of `reftable/`.
        let reftable_c = CString::new("reftable").expect("static");
        if fstatat_optional(commondir_fd, &reftable_c)?.is_some() {
            let (src_rt, _) = openat_dir_same_dev(
                commondir_fd,
                &reftable_c,
                commondir_dev,
                GitOpError::GitMetadataOutsideRoot,
            )?;
            let dst_rt = mkdirat_checked(dst_fd, "reftable", 0o700)?;
            snapshot_dir_tree(
                src_rt.as_fd(),
                dst_rt.as_fd(),
                commondir_dev,
                0,
                budget,
                false,
            )?;
        }

        // 5. Full leaf snapshot of `objects/` (`pack/*` and `00..ff/*`) with empty 0500 `info/`.
        let objects_c = CString::new("objects").expect("static");
        let (src_objects, _) = openat_dir_same_dev(
            commondir_fd,
            &objects_c,
            commondir_dev,
            GitOpError::GitMetadataOutsideRoot,
        )?;
        let dst_objects = mkdirat_checked(dst_fd, "objects", 0o700)?;
        snapshot_objects_dir(
            src_objects.as_fd(),
            dst_objects.as_fd(),
            commondir_dev,
            budget,
        )?;

        // 6. Empty 0500 `hooks/` and `info/` with optional 0400 `exclude` copy (never `attributes`).
        let _shadow_hooks = mkdirat_checked(dst_fd, "hooks", 0o500)?;
        let shadow_info_fd = mkdirat_checked(dst_fd, "info", 0o700)?;
        let info_c = CString::new("info").expect("static");
        if let Some(info_st) = fstatat_optional(commondir_fd, &info_c)?
            && (info_st.st_mode & libc::S_IFMT) == libc::S_IFDIR
        {
            let (comm_info_fd, _) = openat_dir_same_dev(
                commondir_fd,
                &info_c,
                commondir_dev,
                GitOpError::GitMetadataOutsideRoot,
            )?;
            let exclude_c = CString::new("exclude").expect("static");
            if let Some(excl_st) = fstatat_optional(comm_info_fd.as_fd(), &exclude_c)? {
                match excl_st.st_mode & libc::S_IFMT {
                    libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                    libc::S_IFREG => {
                        let (_excl_fd, excl_bytes, _) = openat_reg_read_bounded_keep_fd(
                            comm_info_fd.as_fd(),
                            &exclude_c,
                            commondir_dev,
                            GIT_CONFIG_SCAN_MAX_BYTES,
                            GitOpError::GitConfigForbidden,
                            GitOpError::GitMetadataOutsideRoot,
                        )?;
                        write_shadow_readonly_file(
                            shadow_info_fd.as_fd(),
                            "exclude",
                            &excl_bytes,
                            budget,
                        )?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn create_private_shadow_dir() -> Result<(PathBuf, OwnedFd), GitOpError> {
        let base = std::env::temp_dir();
        let template_path = base.join("clowder-git-XXXXXX");
        let mut template_bytes = template_path.as_os_str().as_bytes().to_vec();
        template_bytes.push(0);
        // SAFETY: `mkdtemp` atomically creates a unique 0700 directory in place.
        let ptr = unsafe { libc::mkdtemp(template_bytes.as_mut_ptr().cast::<libc::c_char>()) };
        if ptr.is_null() {
            return Err(GitOpError::GitFailed);
        }
        template_bytes.pop(); // remove trailing NUL
        let path = PathBuf::from(OsStr::from_bytes(&template_bytes));
        let c_path = CString::new(template_bytes).map_err(|_| GitOpError::GitFailed)?;
        let raw = unsafe { libc::open(c_path.as_ptr(), OPEN_FLAGS_DIR) };
        if raw < 0 {
            let _ = std::fs::remove_dir(&path);
            return Err(GitOpError::GitFailed);
        }
        // SAFETY: `raw` is a valid newly opened directory FD.
        let raw_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(raw_fd.as_fd())?;
        let euid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != euid
            || (st.st_mode & 0o777) != 0o700
        {
            let _ = std::fs::remove_dir(&path);
            return Err(GitOpError::GitFailed);
        }
        let shadow_fd = dup_cloexec_min3(raw_fd.as_fd())?;
        Ok((path, shadow_fd))
    }

    pub(super) struct ShadowSource<'a> {
        pub(super) gitdir_fd: BorrowedFd<'a>,
        pub(super) gitdir_dev: u64,
        pub(super) commondir_fd: BorrowedFd<'a>,
        pub(super) commondir_dev: u64,
        pub(super) is_worktree: bool,
    }

    fn build_shadow_git_dir(
        src: &ShadowSource<'_>,
        safe_config: &SafeGitConfigSummary,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<ShadowGitDir, GitOpError> {
        let mut budget = ShadowCopyBudget::new(deadline, cancelled);
        build_shadow_git_dir_with_budget(src, safe_config, &mut budget)
    }

    pub(super) fn build_shadow_git_dir_with_budget(
        src: &ShadowSource<'_>,
        safe_config: &SafeGitConfigSummary,
        budget: &mut ShadowCopyBudget<'_>,
    ) -> Result<ShadowGitDir, GitOpError> {
        let ShadowSource {
            gitdir_fd,
            gitdir_dev,
            commondir_fd,
            commondir_dev,
            is_worktree,
        } = *src;
        budget.check_time()?;
        let (path, root_shadow_fd) = create_private_shadow_dir()?;
        let build_result: Result<ShadowGitDir, GitOpError> = (|| {
            let head_c = CString::new("HEAD").expect("static");
            let index_c = CString::new("index").expect("static");
            let refs_c = CString::new("refs").expect("static");
            let reftable_c = CString::new("reftable").expect("static");

            // Linked worktree using `reftable` refStorage stores per-worktree HEAD inside
            // `gitdir/reftable/` while shared refs live in `commondir/reftable/`. Mirror
            // both into private `shadow/common/` and `shadow/wt/` (with `commondir=../common`
            // strictly inside our private shadow directory and ZERO symlinks).
            let has_wt_reftable =
                is_worktree && fstatat_optional(gitdir_fd, &reftable_c)?.is_some();

            if has_wt_reftable {
                let common_fd = mkdirat_checked(root_shadow_fd.as_fd(), "common", 0o700)?;
                let wt_fd = mkdirat_checked(root_shadow_fd.as_fd(), "wt", 0o700)?;

                populate_common_shadow_entries(
                    common_fd.as_fd(),
                    commondir_fd,
                    commondir_dev,
                    safe_config,
                    budget,
                )?;

                let (_head_fd, head_bytes, _) = openat_reg_read_bounded_keep_fd(
                    gitdir_fd,
                    &head_c,
                    gitdir_dev,
                    MAX_POINTER_FILE_BYTES,
                    GitOpError::InvalidGitMetadata,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                write_shadow_readonly_file(wt_fd.as_fd(), "HEAD", &head_bytes, budget)?;
                write_shadow_readonly_file(wt_fd.as_fd(), "commondir", b"../common\n", budget)?;

                if fstatat_optional(gitdir_fd, &index_c)?.is_some() {
                    snapshot_copy_file(
                        gitdir_fd,
                        wt_fd.as_fd(),
                        &index_c,
                        gitdir_dev,
                        budget,
                        false,
                    )?;
                }
                if fstatat_optional(gitdir_fd, &refs_c)?.is_some() {
                    let (src_wt_refs, _) = openat_dir_same_dev(
                        gitdir_fd,
                        &refs_c,
                        gitdir_dev,
                        GitOpError::GitMetadataOutsideRoot,
                    )?;
                    let dst_wt_refs = mkdirat_checked(wt_fd.as_fd(), "refs", 0o700)?;
                    snapshot_dir_tree(
                        src_wt_refs.as_fd(),
                        dst_wt_refs.as_fd(),
                        gitdir_dev,
                        0,
                        budget,
                        false,
                    )?;
                }
                let (src_wt_rt, _) = openat_dir_same_dev(
                    gitdir_fd,
                    &reftable_c,
                    gitdir_dev,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                let dst_wt_rt = mkdirat_checked(wt_fd.as_fd(), "reftable", 0o700)?;
                snapshot_dir_tree(
                    src_wt_rt.as_fd(),
                    dst_wt_rt.as_fd(),
                    gitdir_dev,
                    0,
                    budget,
                    false,
                )?;

                let wt_fd3 = dup_cloexec_min3(wt_fd.as_fd())?;
                Ok(ShadowGitDir {
                    path: path.clone(),
                    shadow_fd: wt_fd3,
                })
            } else {
                populate_common_shadow_entries(
                    root_shadow_fd.as_fd(),
                    commondir_fd,
                    commondir_dev,
                    safe_config,
                    budget,
                )?;

                let (_head_fd, head_bytes, _) = openat_reg_read_bounded_keep_fd(
                    gitdir_fd,
                    &head_c,
                    gitdir_dev,
                    MAX_POINTER_FILE_BYTES,
                    GitOpError::InvalidGitMetadata,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                write_shadow_readonly_file(root_shadow_fd.as_fd(), "HEAD", &head_bytes, budget)?;

                if fstatat_optional(gitdir_fd, &index_c)?.is_some() {
                    snapshot_copy_file(
                        gitdir_fd,
                        root_shadow_fd.as_fd(),
                        &index_c,
                        gitdir_dev,
                        budget,
                        false,
                    )?;
                }
                if is_worktree && fstatat_optional(gitdir_fd, &refs_c)?.is_some() {
                    let (src_wt_refs, _) = openat_dir_same_dev(
                        gitdir_fd,
                        &refs_c,
                        gitdir_dev,
                        GitOpError::GitMetadataOutsideRoot,
                    )?;
                    let dst_refs =
                        mkdirat_checked_or_open(root_shadow_fd.as_fd(), &refs_c, 0o700, true)?;
                    snapshot_dir_tree(
                        src_wt_refs.as_fd(),
                        dst_refs.as_fd(),
                        gitdir_dev,
                        0,
                        budget,
                        true,
                    )?;
                }

                Ok(ShadowGitDir {
                    path: path.clone(),
                    shadow_fd: root_shadow_fd,
                })
            }
        })();

        if build_result.is_err() {
            cleanup_shadow_dir(&path);
        }
        build_result
    }

    fn openat_dir_same_dev(
        parent: BorrowedFd<'_>,
        name: &CStr,
        expected_dev: u64,
        mount_err: GitOpError,
    ) -> Result<(OwnedFd, libc::stat), GitOpError> {
        let pre = fstatat_nofollow(parent, name)?;
        match pre.st_mode & libc::S_IFMT {
            libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
            libc::S_IFDIR => {}
            _ => return Err(GitOpError::InvalidGitMetadata),
        }
        let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_DIR) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err));
        }
        // SAFETY: `raw` is a valid newly opened FD.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(GitOpError::InvalidGitMetadata);
        }
        if st.st_dev != expected_dev {
            return Err(mount_err);
        }
        Ok((fd, st))
    }

    fn openat_reg_read_bounded_keep_fd(
        parent: BorrowedFd<'_>,
        name: &CStr,
        expected_dev: u64,
        max_bytes: usize,
        size_err: GitOpError,
        mount_err: GitOpError,
    ) -> Result<(OwnedFd, Vec<u8>, libc::stat), GitOpError> {
        let pre = fstatat_nofollow(parent, name)?;
        match pre.st_mode & libc::S_IFMT {
            libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
            libc::S_IFREG => {}
            _ => return Err(size_err),
        }
        if pre.st_nlink != 1 {
            return Err(mount_err);
        }
        let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), OPEN_FLAGS_FILE) };
        if raw < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(map_errno(err));
        }
        // SAFETY: `raw` is a valid newly opened FD.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(size_err);
        }
        if st.st_dev != expected_dev || st.st_nlink != 1 {
            return Err(mount_err);
        }
        let target_cap = max_bytes.saturating_add(1);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while buf.len() < target_cap {
            let to_read = (target_cap - buf.len()).min(chunk.len());
            let n = unsafe {
                libc::read(
                    fd.as_raw_fd(),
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
                return Err(map_errno(err));
            }
            buf.extend_from_slice(&chunk[..n as usize]);
        }
        if buf.len() > max_bytes {
            return Err(size_err);
        }
        if fstat_fd(fd.as_fd())?.st_nlink != 1 {
            return Err(mount_err);
        }
        Ok((fd, buf, st))
    }

    fn open_dir_under_single_pinned(
        target: &Path,
        pinned: &PinnedAllowedRoot,
        outside_err: GitOpError,
        cancelled: &AtomicBool,
    ) -> Result<(OwnedFd, libc::stat), GitOpError> {
        let Ok(suffix) = target.strip_prefix(pinned.canonical_path()) else {
            return Err(outside_err);
        };
        let mut rel_parts: Vec<&OsStr> = Vec::new();
        for component in suffix.components() {
            match component {
                Component::Normal(part) => rel_parts.push(part),
                _ => return Err(outside_err),
            }
        }
        pinned.verify_unchanged().map_err(|err| match err {
            FileOpError::SymlinkNotAllowed => GitOpError::SymlinkNotAllowed,
            FileOpError::PermissionDenied => GitOpError::PermissionDenied,
            _ => outside_err,
        })?;
        let mut current = dup_cloexec_min3(pinned.fd())?;
        let mut current_st = fstat_fd(current.as_fd())?;
        if current_st.st_dev != pinned.dev() {
            return Err(outside_err);
        }
        for part in rel_parts {
            if cancelled.load(Ordering::Acquire) {
                return Err(GitOpError::Timeout);
            }
            let c_name = CString::new(part.as_bytes()).map_err(|_| outside_err)?;
            let (next_fd, next_st) =
                openat_dir_same_dev(current.as_fd(), &c_name, pinned.dev(), outside_err)?;
            current = next_fd;
            current_st = next_st;
        }
        Ok((current, current_st))
    }

    fn open_dir_under_pinned(
        target: &Path,
        pinned_roots: &[PinnedAllowedRoot],
        outside_err: GitOpError,
        cancelled: &AtomicBool,
    ) -> Result<(OwnedFd, libc::stat, PinnedAllowedRoot), GitOpError> {
        if !target.is_absolute() || pinned_roots.is_empty() {
            return Err(outside_err);
        }
        for pinned in pinned_roots {
            if target.strip_prefix(pinned.canonical_path()).is_err() {
                continue;
            }
            let (fd, st) = open_dir_under_single_pinned(target, pinned, outside_err, cancelled)?;
            return Ok((fd, st, pinned.clone()));
        }
        Err(outside_err)
    }

    fn read_pointer_line_snapshot(
        parent: BorrowedFd<'_>,
        name: &str,
        expected_dev: u64,
    ) -> Result<(String, ScannedFileSnapshot, libc::stat, [u8; 32]), GitOpError> {
        let c_name = CString::new(name).map_err(|_| GitOpError::InvalidGitMetadata)?;
        let (fd, bytes, st) = openat_reg_read_bounded_keep_fd(
            parent,
            &c_name,
            expected_dev,
            MAX_POINTER_FILE_BYTES,
            GitOpError::InvalidGitMetadata,
            GitOpError::GitMetadataOutsideRoot,
        )?;
        let digest = sha256_bytes(&bytes);
        let text = std::str::from_utf8(&bytes).map_err(|_| GitOpError::InvalidGitMetadata)?;
        let trimmed = text
            .strip_suffix('\n')
            .unwrap_or(text)
            .strip_suffix('\r')
            .unwrap_or(text.strip_suffix('\n').unwrap_or(text));
        if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(GitOpError::InvalidGitMetadata);
        }
        let snapshot = ScannedFileSnapshot::Present {
            _fd: fd,
            dev: st.st_dev,
            ino: st.st_ino,
            sha256: digest,
        };
        Ok((trimmed.to_owned(), snapshot, st, digest))
    }

    fn verify_file_snapshot(
        dir_fd: BorrowedFd<'_>,
        filename: &str,
        expected_dev: u64,
        max_bytes: usize,
        expected: &ScannedFileSnapshot,
        mismatch_err: GitOpError,
    ) -> Result<(), GitOpError> {
        let c_name = CString::new(filename).map_err(|_| mismatch_err)?;
        match expected {
            ScannedFileSnapshot::Absent => match fstatat_optional(dir_fd, &c_name)? {
                None => Ok(()),
                Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                    Err(GitOpError::SymlinkNotAllowed)
                }
                Some(_) => Err(mismatch_err),
            },
            ScannedFileSnapshot::Present {
                dev, ino, sha256, ..
            } => {
                let Some(pre) = fstatat_optional(dir_fd, &c_name)? else {
                    return Err(mismatch_err);
                };
                match pre.st_mode & libc::S_IFMT {
                    libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                    libc::S_IFREG => {}
                    _ => return Err(mismatch_err),
                }
                let (_live_fd, bytes, st) = openat_reg_read_bounded_keep_fd(
                    dir_fd,
                    &c_name,
                    expected_dev,
                    max_bytes,
                    mismatch_err,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                if st.st_dev != *dev || st.st_ino != *ino || sha256_bytes(&bytes) != *sha256 {
                    return Err(mismatch_err);
                }
                Ok(())
            }
        }
    }

    fn verify_no_alternates_or_symlink_meta(
        dir_fd: BorrowedFd<'_>,
        expected_dev: u64,
        require_objects: bool,
    ) -> Result<(), GitOpError> {
        let objects_name = CString::new("objects").expect("static");
        match fstatat_optional(dir_fd, &objects_name)? {
            Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                return Err(GitOpError::SymlinkNotAllowed);
            }
            Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
                let (objects_fd, _) = openat_dir_same_dev(
                    dir_fd,
                    &objects_name,
                    expected_dev,
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                let info_name = CString::new("info").expect("static");
                if let Some(info_st) = fstatat_optional(objects_fd.as_fd(), &info_name)? {
                    match info_st.st_mode & libc::S_IFMT {
                        libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                        libc::S_IFDIR => {
                            let (info_fd, _) = openat_dir_same_dev(
                                objects_fd.as_fd(),
                                &info_name,
                                expected_dev,
                                GitOpError::GitMetadataOutsideRoot,
                            )?;
                            for alt_entry in ["alternates", "http-alternates"] {
                                let alt_c = CString::new(alt_entry).expect("static");
                                if let Some(alt_st) = fstatat_optional(info_fd.as_fd(), &alt_c)? {
                                    if (alt_st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                                        return Err(GitOpError::SymlinkNotAllowed);
                                    }
                                    return Err(GitOpError::GitMetadataOutsideRoot);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some(_) => return Err(GitOpError::InvalidGitMetadata),
            None if require_objects => return Err(GitOpError::InvalidGitMetadata),
            None => {}
        }

        // Check `info/attributes` and `info/exclude` are not symlinks escaping root.
        let info_name = CString::new("info").expect("static");
        if let Some(info_st) = fstatat_optional(dir_fd, &info_name)? {
            match info_st.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
                libc::S_IFDIR => {
                    let (info_fd, _) = openat_dir_same_dev(
                        dir_fd,
                        &info_name,
                        expected_dev,
                        GitOpError::GitMetadataOutsideRoot,
                    )?;
                    for entry in ["attributes", "exclude"] {
                        let c_entry = CString::new(entry).expect("static");
                        if let Some(entry_st) = fstatat_optional(info_fd.as_fd(), &c_entry)?
                            && (entry_st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                        {
                            return Err(GitOpError::SymlinkNotAllowed);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn scan_optional_config_file(
        dir_fd: BorrowedFd<'_>,
        filename: &str,
        expected_dev: u64,
    ) -> Result<(ScannedFileSnapshot, SafeGitConfigSummary), GitOpError> {
        let c_name = CString::new(filename).map_err(|_| GitOpError::GitConfigForbidden)?;
        let Some(st) = fstatat_optional(dir_fd, &c_name)? else {
            return Ok((ScannedFileSnapshot::Absent, SafeGitConfigSummary::default()));
        };
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => return Err(GitOpError::SymlinkNotAllowed),
            libc::S_IFREG => {}
            _ => return Err(GitOpError::GitConfigForbidden),
        }
        let (fd, bytes, open_st) = openat_reg_read_bounded_keep_fd(
            dir_fd,
            &c_name,
            expected_dev,
            GIT_CONFIG_SCAN_MAX_BYTES,
            GitOpError::GitConfigForbidden,
            GitOpError::GitMetadataOutsideRoot,
        )?;
        let summary = scan_git_config_bytes_with_summary(&bytes)?;
        Ok((
            ScannedFileSnapshot::Present {
                _fd: fd,
                dev: open_st.st_dev,
                ino: open_st.st_ino,
                sha256: sha256_bytes(&bytes),
            },
            summary,
        ))
    }

    /// Resolve and validate bound workspace Git metadata (standard `.git` dir or
    /// linked worktree `.git` file) strictly within pinned allow/metadata roots,
    /// retaining pinned FDs and config/pointer SHA-256 snapshots for pre-exec and
    /// post-exec TOCTOU verification.
    pub fn resolve_and_validate_repo(
        canonical_root: &Path,
        pinned_workspace_roots: &[PinnedAllowedRoot],
        pinned_metadata_roots: &[PinnedAllowedRoot],
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<ValidatedGitRepo, GitOpError> {
        resolve_with(
            canonical_root,
            pinned_workspace_roots,
            pinned_metadata_roots,
            deadline,
            cancelled,
            build_shadow_git_dir,
        )
    }

    type PrepareShadow<S> =
        fn(&ShadowSource<'_>, &SafeGitConfigSummary, Instant, &AtomicBool) -> Result<S, GitOpError>;

    fn resolve_with<S>(
        canonical_root: &Path,
        pinned_workspace_roots: &[PinnedAllowedRoot],
        pinned_metadata_roots: &[PinnedAllowedRoot],
        deadline: Instant,
        cancelled: &AtomicBool,
        prepare: PrepareShadow<S>,
    ) -> Result<ValidatedGitRepo<S>, GitOpError> {
        let (workspace_fd, workspace_st, workspace_pinned) = open_dir_under_pinned(
            canonical_root,
            pinned_workspace_roots,
            GitOpError::InvalidDirectory,
            cancelled,
        )?;

        // Inspect ONLY `<workspace>/.git` directly (NO parent-directory discovery).
        let dot_git = CString::new(".git").expect("static");
        let Some(dot_git_st) = fstatat_optional(workspace_fd.as_fd(), &dot_git)? else {
            return Err(GitOpError::NotAGitRepository);
        };

        let workspace_watch =
            WorkspaceWatch::start(workspace_fd.as_fd(), canonical_root, deadline, cancelled)?;
        match dot_git_st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => Err(GitOpError::SymlinkNotAllowed),
            libc::S_IFDIR => {
                let (gitdir_fd, gitdir_st) = openat_dir_same_dev(
                    workspace_fd.as_fd(),
                    &dot_git,
                    workspace_pinned.dev(),
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                let gitdir_canonical = canonical_root.join(".git");
                // Confirm `.git` also falls inside an unchanged pinned metadata root.
                let (meta_gitdir_fd, meta_gitdir_st, metadata_pinned) = open_dir_under_pinned(
                    &gitdir_canonical,
                    pinned_metadata_roots,
                    GitOpError::GitMetadataOutsideRoot,
                    cancelled,
                )?;
                if meta_gitdir_st.st_dev != gitdir_st.st_dev
                    || meta_gitdir_st.st_ino != gitdir_st.st_ino
                {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }

                // A standard `.git` directory must not secretly redirect via `commondir`.
                let commondir_name = CString::new("commondir").expect("static");
                if let Some(st) = fstatat_optional(gitdir_fd.as_fd(), &commondir_name)? {
                    if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                        return Err(GitOpError::SymlinkNotAllowed);
                    }
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }

                // HEAD must be a non-symlink regular file.
                let head_name = CString::new("HEAD").expect("static");
                match fstatat_optional(gitdir_fd.as_fd(), &head_name)? {
                    Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                        return Err(GitOpError::SymlinkNotAllowed);
                    }
                    Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {}
                    _ => return Err(GitOpError::InvalidGitMetadata),
                }

                verify_no_alternates_or_symlink_meta(gitdir_fd.as_fd(), gitdir_st.st_dev, true)?;
                let (gitdir_config, mut safe_config) =
                    scan_optional_config_file(gitdir_fd.as_fd(), "config", gitdir_st.st_dev)?;
                let (gitdir_worktree_config, wt_cfg_summary) = scan_optional_config_file(
                    gitdir_fd.as_fd(),
                    "config.worktree",
                    gitdir_st.st_dev,
                )?;
                safe_config.merge_from(&wt_cfg_summary);
                let (commondir_config, _) =
                    scan_optional_config_file(meta_gitdir_fd.as_fd(), "config", gitdir_st.st_dev)?;
                let (commondir_worktree_config, _) = scan_optional_config_file(
                    meta_gitdir_fd.as_fd(),
                    "config.worktree",
                    gitdir_st.st_dev,
                )?;
                let shadow = prepare(
                    &ShadowSource {
                        gitdir_fd: gitdir_fd.as_fd(),
                        gitdir_dev: gitdir_st.st_dev,
                        commondir_fd: meta_gitdir_fd.as_fd(),
                        commondir_dev: meta_gitdir_st.st_dev,
                        is_worktree: false,
                    },
                    &safe_config,
                    deadline,
                    cancelled,
                )?;

                Ok(ValidatedGitRepo {
                    workspace_canonical: canonical_root.to_path_buf(),
                    commondir_canonical: gitdir_canonical.clone(),
                    gitdir_canonical,
                    is_worktree: false,
                    workspace_pinned,
                    commondir_pinned: metadata_pinned.clone(),
                    metadata_pinned,
                    workspace_fd,
                    workspace_watch,
                    workspace_dev: workspace_st.st_dev,
                    workspace_ino: workspace_st.st_ino,
                    gitdir_fd,
                    gitdir_dev: gitdir_st.st_dev,
                    gitdir_ino: gitdir_st.st_ino,
                    commondir_fd: meta_gitdir_fd,
                    commondir_dev: meta_gitdir_st.st_dev,
                    commondir_ino: meta_gitdir_st.st_ino,
                    dot_git_dev: gitdir_st.st_dev,
                    dot_git_ino: gitdir_st.st_ino,
                    worktree_proof: None,
                    commondir_config,
                    commondir_worktree_config,
                    gitdir_config,
                    gitdir_worktree_config,
                    shadow,
                })
            }
            libc::S_IFREG => {
                // Linked worktree `.git` pointer file.
                let (line, _dot_git_snap, file_st, dot_git_sha256) = read_pointer_line_snapshot(
                    workspace_fd.as_fd(),
                    ".git",
                    workspace_pinned.dev(),
                )?;
                let Some(raw_gitdir) = line.strip_prefix("gitdir: ") else {
                    return Err(GitOpError::InvalidGitMetadata);
                };
                let gitdir_canonical = lexical_resolve_path(canonical_root, raw_gitdir)?;
                let (gitdir_fd, gitdir_st, metadata_pinned) = open_dir_under_pinned(
                    &gitdir_canonical,
                    pinned_metadata_roots,
                    GitOpError::GitMetadataOutsideRoot,
                    cancelled,
                )?;

                // Read `gitdir/commondir` and verify it also stays inside allowed metadata roots.
                let (raw_commondir, commondir_ptr, _, _) = read_pointer_line_snapshot(
                    gitdir_fd.as_fd(),
                    "commondir",
                    metadata_pinned.dev(),
                )?;
                let commondir_canonical = lexical_resolve_path(&gitdir_canonical, &raw_commondir)?;
                let (commondir_fd, commondir_st, commondir_pinned) = open_dir_under_pinned(
                    &commondir_canonical,
                    pinned_metadata_roots,
                    GitOpError::GitMetadataOutsideRoot,
                    cancelled,
                )?;

                // Bidirectional check 1: `gitdir` must be strictly `commondir/worktrees/<name>`
                // and opening that path from `commondir_fd` must yield the exact `gitdir` inode.
                let Ok(rel_under_common) = gitdir_canonical.strip_prefix(&commondir_canonical)
                else {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                };
                let rel_parts: Vec<&OsStr> = rel_under_common
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(p) => Some(p),
                        _ => None,
                    })
                    .collect();
                if rel_parts.len() != 2 || rel_parts[0] != OsStr::new("worktrees") {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                let wt_dir_c = CString::new("worktrees").expect("static");
                let (wt_parent_fd, _) = openat_dir_same_dev(
                    commondir_fd.as_fd(),
                    &wt_dir_c,
                    commondir_pinned.dev(),
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                let worktree_name = rel_parts[1].to_os_string();
                let wt_name_c = CString::new(worktree_name.as_bytes())
                    .map_err(|_| GitOpError::GitMetadataOutsideRoot)?;
                let (_wt_verified_fd, wt_verified_st) = openat_dir_same_dev(
                    wt_parent_fd.as_fd(),
                    &wt_name_c,
                    commondir_pinned.dev(),
                    GitOpError::GitMetadataOutsideRoot,
                )?;
                if wt_verified_st.st_dev != gitdir_st.st_dev
                    || wt_verified_st.st_ino != gitdir_st.st_ino
                {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }

                // Bidirectional check 2: `gitdir/gitdir` must strictly point back to `workspace/.git`.
                let (raw_back_gitdir, back_gitdir_ptr, _, _) =
                    read_pointer_line_snapshot(gitdir_fd.as_fd(), "gitdir", metadata_pinned.dev())?;
                let back_gitdir = lexical_resolve_path(&gitdir_canonical, &raw_back_gitdir)?;
                let expected_workspace_dot_git = canonical_root.join(".git");
                if back_gitdir != expected_workspace_dot_git {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }
                // Confirm workspace/.git inode has not been swapped since we opened it.
                let live_dot_git = fstatat_nofollow(workspace_fd.as_fd(), &dot_git)?;
                if live_dot_git.st_dev != file_st.st_dev || live_dot_git.st_ino != file_st.st_ino {
                    return Err(GitOpError::GitMetadataOutsideRoot);
                }

                // Validate HEAD, objects, no alternates, no symlinked info files.
                let head_name = CString::new("HEAD").expect("static");
                match fstatat_optional(gitdir_fd.as_fd(), &head_name)? {
                    Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                        return Err(GitOpError::SymlinkNotAllowed);
                    }
                    Some(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG => {}
                    _ => return Err(GitOpError::InvalidGitMetadata),
                }
                verify_no_alternates_or_symlink_meta(
                    commondir_fd.as_fd(),
                    commondir_st.st_dev,
                    true,
                )?;
                verify_no_alternates_or_symlink_meta(gitdir_fd.as_fd(), gitdir_st.st_dev, false)?;

                // Pre-scan ALL config files Git could read and retain their FD/inode/SHA-256 snapshots.
                let (commondir_config, mut safe_config) =
                    scan_optional_config_file(commondir_fd.as_fd(), "config", commondir_st.st_dev)?;
                let (commondir_worktree_config, c_wt_summary) = scan_optional_config_file(
                    commondir_fd.as_fd(),
                    "config.worktree",
                    commondir_st.st_dev,
                )?;
                let (gitdir_config, g_summary) =
                    scan_optional_config_file(gitdir_fd.as_fd(), "config", gitdir_st.st_dev)?;
                let (gitdir_worktree_config, g_wt_summary) = scan_optional_config_file(
                    gitdir_fd.as_fd(),
                    "config.worktree",
                    gitdir_st.st_dev,
                )?;
                safe_config.merge_from(&c_wt_summary);
                safe_config.merge_from(&g_summary);
                safe_config.merge_from(&g_wt_summary);
                let shadow = prepare(
                    &ShadowSource {
                        gitdir_fd: gitdir_fd.as_fd(),
                        gitdir_dev: gitdir_st.st_dev,
                        commondir_fd: commondir_fd.as_fd(),
                        commondir_dev: commondir_st.st_dev,
                        is_worktree: true,
                    },
                    &safe_config,
                    deadline,
                    cancelled,
                )?;

                Ok(ValidatedGitRepo {
                    workspace_canonical: canonical_root.to_path_buf(),
                    gitdir_canonical,
                    commondir_canonical,
                    is_worktree: true,
                    workspace_pinned,
                    metadata_pinned,
                    commondir_pinned,
                    workspace_fd,
                    workspace_watch,
                    workspace_dev: workspace_st.st_dev,
                    workspace_ino: workspace_st.st_ino,
                    gitdir_fd,
                    gitdir_dev: gitdir_st.st_dev,
                    gitdir_ino: gitdir_st.st_ino,
                    commondir_fd,
                    commondir_dev: commondir_st.st_dev,
                    commondir_ino: commondir_st.st_ino,
                    dot_git_dev: file_st.st_dev,
                    dot_git_ino: file_st.st_ino,
                    worktree_proof: Some(LinkedWorktreeProof {
                        dot_git_sha256,
                        worktree_name,
                        commondir_ptr,
                        back_gitdir_ptr,
                    }),
                    commondir_config,
                    commondir_worktree_config,
                    gitdir_config,
                    gitdir_worktree_config,
                    shadow,
                })
            }
            _ => Err(GitOpError::InvalidGitMetadata),
        }
    }

    pub struct GitRunOutput {
        pub stdout: Vec<u8>,
        pub truncated_output: bool,
        pub exit_code: Option<i32>,
    }

    /// Guard that kills the entire child process group (`-pgid`) and reaps the
    /// child BEFORE releasing the PID so PID reuse can never signal an unrelated process.
    struct ChildGroupGuard {
        child: Child,
        reaped: bool,
    }

    impl ChildGroupGuard {
        fn new(child: Child) -> Self {
            Self {
                child,
                reaped: false,
            }
        }

        fn kill_group_and_wait(&mut self) {
            if !self.reaped {
                let pgid = self.child.id() as libc::pid_t;
                if pgid > 0 {
                    // Send SIGKILL to the entire process group before reaping.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                let _ = self.child.wait();
                self.reaped = true;
            }
        }

        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            if self.reaped {
                return Ok(None);
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    Ok(Some(status))
                }
                other => other,
            }
        }
    }

    impl Drop for ChildGroupGuard {
        fn drop(&mut self) {
            self.kill_group_and_wait();
        }
    }

    fn set_nonblocking(fd: libc::c_int) -> Result<(), GitOpError> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(GitOpError::GitFailed);
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(GitOpError::GitFailed);
        }
        Ok(())
    }

    /// Execute `git` against the per-request private snapshot `GIT_DIR` (`0700`)
    /// anchored via `/proc/self/fd/<shadow_fd>` and `fchdir(ws_child_fd)` (`--work-tree=.`),
    /// with all inherited FDs allocated >= 3, cleared environment, fixed read-only flags,
    /// process group isolation (`setpgid(0, 0)`), bounded stdout/stderr, deadline enforcement,
    /// and pre-/post-exec TOCTOU re-verification.
    pub fn run_git_command(
        git_binary: &Path,
        repo: &ValidatedGitRepo,
        subcommand_args: &[OsString],
        max_stdout_bytes: usize,
        deadline: Instant,
        cancelled: &AtomicBool,
        #[cfg(test)] after_reverify_hook: Option<&TestHook>,
    ) -> Result<GitRunOutput, GitOpError> {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(GitOpError::Timeout);
        }
        repo.reverify_before_exec(cancelled)?;

        #[cfg(test)]
        if let Some(hook) = after_reverify_hook {
            hook();
        }

        // Ensure `ws_child_fd` is >= 3 so closed stdin/stdout/stderr (0..2) in the
        // Daemon process can never be overwritten before `fchdir` runs in `pre_exec`.
        let ws_child_fd = dup_cloexec_min3(repo.workspace_fd.as_fd())?;
        let ws_raw = ws_child_fd.as_raw_fd();
        let shadow_raw = repo.shadow.shadow_fd.as_raw_fd();
        let shadow_fd_path = format!("/proc/self/fd/{shadow_raw}");

        let mut cmd = Command::new(git_binary);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .arg("--no-optional-locks")
            .arg("--no-pager")
            .arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .arg("-c")
            .arg("include.path=/dev/null")
            .arg("-c")
            .arg("submodule.recurse=false")
            .arg("-c")
            .arg("status.submoduleSummary=false")
            .arg("-c")
            .arg("diff.ignoreSubmodules=dirty")
            .arg("-c")
            .arg("core.attributesFile=/dev/null")
            .arg("-c")
            .arg("core.excludesFile=/dev/null")
            .arg("-c")
            .arg("core.pager=cat")
            .arg("-c")
            .arg("core.quotePath=false")
            .arg("-c")
            .arg("color.ui=false")
            .arg("-c")
            .arg("diff.external=")
            .arg("-c")
            .arg("diff.noprefix=false")
            .arg("-c")
            .arg("diff.mnemonicPrefix=false")
            .arg("--git-dir")
            .arg(&shadow_fd_path)
            .arg("--work-tree")
            .arg(".")
            .args(subcommand_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // SAFETY: `setpgid`, `fchdir`, and `fcntl` are all async-signal-safe POSIX
        // syscalls and the closure captures only Copy integer FD values (>= 3).
        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fchdir(ws_raw) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(shadow_raw, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                GitOpError::GitUnavailable
            } else {
                GitOpError::GitFailed
            }
        })?;
        drop(ws_child_fd);

        let stdout_pipe = child.stdout.take().ok_or(GitOpError::GitFailed)?;
        let stderr_pipe = child.stderr.take().ok_or(GitOpError::GitFailed)?;
        let mut guard = ChildGroupGuard::new(child);

        set_nonblocking(stdout_pipe.as_raw_fd())?;
        set_nonblocking(stderr_pipe.as_raw_fd())?;

        let stdout_cap = max_stdout_bytes.saturating_add(1);
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let mut stdout_eof = false;
        let mut stderr_eof = false;
        let mut chunk = [0u8; 16 * 1024];

        while !stdout_eof || !stderr_eof {
            if cancelled.load(Ordering::Acquire) {
                guard.kill_group_and_wait();
                return Err(GitOpError::Timeout);
            }
            let now = Instant::now();
            if now >= deadline {
                guard.kill_group_and_wait();
                return Err(GitOpError::Timeout);
            }
            let remaining_ms =
                deadline.saturating_duration_since(now).as_millis().min(50) as libc::c_int;

            let mut fds = [
                libc::pollfd {
                    fd: if stdout_eof {
                        -1
                    } else {
                        stdout_pipe.as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if stderr_eof {
                        -1
                    } else {
                        stderr_pipe.as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                repo.workspace_watch.poll_fd(),
            ];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, remaining_ms.max(1)) };
            if rc < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                guard.kill_group_and_wait();
                return Err(GitOpError::GitFailed);
            }

            if fds[2].revents != 0 {
                guard.kill_group_and_wait();
                // Preserve more specific errors for persistent changes.
                repo.reverify_before_exec(cancelled)?;
                return Err(GitOpError::InvalidDirectory);
            }

            if !stdout_eof && fds[0].revents != 0 {
                loop {
                    let remaining_cap = stdout_cap.saturating_sub(stdout_buf.len());
                    if remaining_cap == 0 {
                        // Stdout exceeded hard byte cap: terminate process group promptly.
                        guard.kill_group_and_wait();
                        repo.reverify_before_exec(cancelled)?;
                        return Ok(GitRunOutput {
                            stdout: stdout_buf,
                            truncated_output: true,
                            exit_code: None,
                        });
                    }
                    let to_read = remaining_cap.min(chunk.len());
                    let n = unsafe {
                        libc::read(
                            stdout_pipe.as_raw_fd(),
                            chunk.as_mut_ptr().cast::<libc::c_void>(),
                            to_read,
                        )
                    };
                    if n == 0 {
                        stdout_eof = true;
                        break;
                    }
                    if n < 0 {
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                            break;
                        }
                        if err == libc::EINTR {
                            continue;
                        }
                        guard.kill_group_and_wait();
                        return Err(GitOpError::GitFailed);
                    }
                    stdout_buf.extend_from_slice(&chunk[..n as usize]);
                    if stdout_buf.len() >= stdout_cap {
                        guard.kill_group_and_wait();
                        repo.reverify_before_exec(cancelled)?;
                        return Ok(GitRunOutput {
                            stdout: stdout_buf,
                            truncated_output: true,
                            exit_code: None,
                        });
                    }
                }
            }

            if !stderr_eof && fds[1].revents != 0 {
                loop {
                    let n = unsafe {
                        libc::read(
                            stderr_pipe.as_raw_fd(),
                            chunk.as_mut_ptr().cast::<libc::c_void>(),
                            chunk.len(),
                        )
                    };
                    if n == 0 {
                        stderr_eof = true;
                        break;
                    }
                    if n < 0 {
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                            break;
                        }
                        if err == libc::EINTR {
                            continue;
                        }
                        guard.kill_group_and_wait();
                        return Err(GitOpError::GitFailed);
                    }
                    // Retain only a small bounded prefix in memory (never sent to client)
                    // while draining remaining bytes so the child never blocks on stderr.
                    if stderr_buf.len() < MAX_STDERR_BYTES {
                        let keep = (MAX_STDERR_BYTES - stderr_buf.len()).min(n as usize);
                        stderr_buf.extend_from_slice(&chunk[..keep]);
                    }
                }
            }
        }
        drop(stdout_pipe);
        drop(stderr_pipe);

        // Wait for process exit within remaining deadline; kill process group if still alive.
        loop {
            match guard.try_wait() {
                Ok(Some(status)) => {
                    repo.reverify_before_exec(cancelled)?;
                    return Ok(GitRunOutput {
                        stdout: stdout_buf,
                        truncated_output: false,
                        exit_code: status.code(),
                    });
                }
                Ok(None) => {
                    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        guard.kill_group_and_wait();
                        return Err(GitOpError::Timeout);
                    }
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(10));
                    std::thread::sleep(sleep_for);
                }
                Err(_) => {
                    guard.kill_group_and_wait();
                    return Err(GitOpError::GitFailed);
                }
            }
        }
    }
}

/// Inspect only a dedicated linked checkout against a pre-approved common directory.
/// Use the same shadow metadata and limited Git subprocesses as read-only status.
#[cfg(target_os = "linux")]
pub(crate) fn check_candidate(
    workspace: &PinnedAllowedRoot,
    common: &PinnedAllowedRoot,
) -> Result<(String, String, String, PathBuf), GitOpError> {
    let cancelled = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(GIT_REQUEST_TIMEOUT_SECS);
    let repo = linux_git::resolve_and_validate_repo(
        workspace.canonical_path(),
        std::slice::from_ref(workspace),
        std::slice::from_ref(common),
        deadline,
        &cancelled,
    )?;
    if !repo.is_worktree || repo.commondir_canonical != common.canonical_path() {
        return Err(GitOpError::InvalidDirectory);
    }
    let WorktreeState::Clean((branch, head, tree)) = worktree_head(&repo, deadline, &cancelled)?
    else {
        return Err(GitOpError::InvalidDirectory);
    };
    Ok((branch, head, tree, repo.gitdir_canonical))
}

#[cfg(target_os = "linux")]
enum WorktreeState<T> {
    Clean(T),
    Changed,
}

#[cfg(target_os = "linux")]
fn worktree_head(
    repo: &linux_git::ValidatedGitRepo,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<WorktreeState<(String, String, String)>, GitOpError> {
    let read = |args: &[&str]| {
        let run = linux_git::run_git_command(
            Path::new(DEFAULT_GIT_BINARY),
            repo,
            &args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
            MAX_STATUS_STDOUT_BYTES,
            deadline,
            cancelled,
            #[cfg(test)]
            None,
        )?;
        if run.exit_code != Some(0) || run.truncated_output {
            return Err(GitOpError::GitFailed);
        }
        Ok(run.stdout)
    };
    // Status alone may hide assume-unchanged, skip-worktree or a dirty
    // submodule. Only ordinary indexed files are supported in this profile.
    let index = read(&["ls-files", "--stage", "-v", "-z"])?;
    if index.split(|b| *b == 0).any(|line| {
        !line.is_empty() && !line.starts_with(b"H 100644 ") && !line.starts_with(b"H 100755 ")
    }) {
        return Ok(WorktreeState::Changed);
    }
    let status = read(&[
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--untracked-files=all",
        "--ignored=matching",
        "--ignore-submodules=dirty",
    ])?;
    if status
        .split(|b| *b == 0)
        .any(|line| !line.is_empty() && !line.starts_with(b"# "))
    {
        return Ok(WorktreeState::Changed);
    }
    let parsed = parse_porcelain_v2_z(&status, 1, false)?;
    let tree = read(&["rev-parse", "--verify", "HEAD^{tree}"])?;
    let tree = std::str::from_utf8(&tree)
        .map_err(|_| GitOpError::InvalidGitMetadata)?
        .trim_end();
    if !matches!(tree.len(), 40 | 64) || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GitOpError::InvalidGitMetadata);
    }
    Ok(WorktreeState::Clean((
        parsed.branch.ok_or(GitOpError::InvalidDirectory)?,
        parsed.head_oid.ok_or(GitOpError::InvalidDirectory)?,
        tree.to_owned(),
    )))
}

fn parse_status_xy_char(byte: u8) -> GitChangeKind {
    match byte {
        b'.' => GitChangeKind::Unmodified,
        b'M' => GitChangeKind::Modified,
        b'A' => GitChangeKind::Added,
        b'D' => GitChangeKind::Deleted,
        b'R' => GitChangeKind::Renamed,
        b'C' => GitChangeKind::Copied,
        b'T' => GitChangeKind::TypeChanged,
        b'U' => GitChangeKind::Unmerged,
        _ => GitChangeKind::Modified,
    }
}

fn decode_safe_status_path(raw: &[u8]) -> (Option<String>, bool) {
    match std::str::from_utf8(raw) {
        Ok(text) if validate_relative_file_path(text, false).is_ok() => {
            (Some(text.to_owned()), false)
        }
        _ => (None, true),
    }
}

struct ParsedPorcelainStatus {
    branch: Option<String>,
    head_oid: Option<String>,
    unborn: bool,
    entries: Vec<(Vec<u8>, GitStatusEntry)>,
    truncated: bool,
    has_staged: bool,
    has_unstaged_tracked: bool,
}

/// Parse `git status --porcelain=v2 -z --branch --untracked-files=all` output.
fn parse_porcelain_v2_z(
    bytes: &[u8],
    max_entries: usize,
    stdout_truncated: bool,
) -> Result<ParsedPorcelainStatus, GitOpError> {
    let mut branch: Option<String> = None;
    let mut head_oid: Option<String> = None;
    let mut unborn = false;
    let mut entries: Vec<(Vec<u8>, GitStatusEntry)> = Vec::new();
    let mut truncated = stdout_truncated;
    let mut has_staged = false;
    let mut has_unstaged_tracked = false;

    // Split on NUL terminators; if stdout was truncated, drop the trailing partial record.
    let mut records: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    if bytes.ends_with(&[0]) || stdout_truncated {
        let _ = records.pop();
    }

    let mut idx = 0usize;
    while idx < records.len() {
        let rec = records[idx];
        idx += 1;
        if rec.is_empty() {
            continue;
        }
        if let Some(rest) = rec.strip_prefix(b"# ") {
            if let Some(oid_bytes) = rest.strip_prefix(b"branch.oid ") {
                if oid_bytes == b"(initial)" {
                    unborn = true;
                    head_oid = None;
                } else if let Ok(oid) = std::str::from_utf8(oid_bytes) {
                    unborn = false;
                    head_oid = Some(oid.to_owned());
                }
            } else if let Some(head_bytes) = rest.strip_prefix(b"branch.head ")
                && head_bytes != b"(detached)"
                && let Ok(head) = std::str::from_utf8(head_bytes)
                && !head.is_empty()
                && head.len() <= 1024
                && !head.chars().any(char::is_control)
            {
                branch = Some(head.to_owned());
            }
            continue;
        }

        if entries.len() >= max_entries {
            truncated = true;
            // Still skip `origPath` token for type `2` records to keep stream aligned.
            if rec.starts_with(b"2 ") && idx < records.len() {
                idx += 1;
            }
            continue;
        }

        if rec.starts_with(b"1 ") {
            // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
            let Some((fields, path_bytes)) = split_n_spaces(rec, 8) else {
                continue;
            };
            if fields[1].len() != 2 || fields[2].len() != 4 {
                continue;
            }
            let staged = parse_status_xy_char(fields[1][0]);
            let unstaged = parse_status_xy_char(fields[1][1]);
            let submodule = fields[2][0] == b'S';
            if staged != GitChangeKind::Unmodified {
                has_staged = true;
            }
            if unstaged != GitChangeKind::Unmodified {
                has_unstaged_tracked = true;
            }
            let (path, invalid_utf8) = decode_safe_status_path(path_bytes);
            entries.push((
                path_bytes.to_vec(),
                GitStatusEntry {
                    path,
                    orig_path: None,
                    staged,
                    unstaged,
                    untracked: false,
                    renamed: staged == GitChangeKind::Renamed || unstaged == GitChangeKind::Renamed,
                    binary: false,
                    submodule,
                    invalid_utf8,
                },
            ));
        } else if rec.starts_with(b"2 ") {
            // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>\0`
            let Some(orig_bytes) = records.get(idx).copied() else {
                // Truncated mid-rename record.
                truncated = true;
                break;
            };
            idx += 1;
            let Some((fields, path_bytes)) = split_n_spaces(rec, 9) else {
                continue;
            };
            if fields[1].len() != 2 || fields[2].len() != 4 {
                continue;
            }
            let staged = parse_status_xy_char(fields[1][0]);
            let unstaged = parse_status_xy_char(fields[1][1]);
            let submodule = fields[2][0] == b'S';
            if staged != GitChangeKind::Unmodified {
                has_staged = true;
            }
            if unstaged != GitChangeKind::Unmodified {
                has_unstaged_tracked = true;
            }
            let (path, path_invalid) = decode_safe_status_path(path_bytes);
            let (orig_path, orig_invalid) = decode_safe_status_path(orig_bytes);
            entries.push((
                path_bytes.to_vec(),
                GitStatusEntry {
                    path,
                    orig_path,
                    staged,
                    unstaged,
                    untracked: false,
                    renamed: staged == GitChangeKind::Renamed || unstaged == GitChangeKind::Renamed,
                    binary: false,
                    submodule,
                    invalid_utf8: path_invalid || orig_invalid,
                },
            ));
        } else if rec.starts_with(b"u ") {
            // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
            let Some((fields, path_bytes)) = split_n_spaces(rec, 10) else {
                continue;
            };
            if fields[2].len() != 4 {
                continue;
            }
            let submodule = fields[2][0] == b'S';
            has_staged = true;
            has_unstaged_tracked = true;
            let (path, invalid_utf8) = decode_safe_status_path(path_bytes);
            entries.push((
                path_bytes.to_vec(),
                GitStatusEntry {
                    path,
                    orig_path: None,
                    staged: GitChangeKind::Unmerged,
                    unstaged: GitChangeKind::Unmerged,
                    untracked: false,
                    renamed: false,
                    binary: false,
                    submodule,
                    invalid_utf8,
                },
            ));
        } else if let Some(path_bytes) = rec.strip_prefix(b"? ") {
            let (path, invalid_utf8) = decode_safe_status_path(path_bytes);
            entries.push((
                path_bytes.to_vec(),
                GitStatusEntry {
                    path,
                    orig_path: None,
                    staged: GitChangeKind::Unmodified,
                    unstaged: GitChangeKind::Untracked,
                    untracked: true,
                    renamed: false,
                    binary: false,
                    submodule: false,
                    invalid_utf8,
                },
            ));
        }
    }

    if !unborn && head_oid.is_none() {
        return Err(GitOpError::GitFailed);
    }

    Ok(ParsedPorcelainStatus {
        branch,
        head_oid,
        unborn,
        entries,
        truncated,
        has_staged,
        has_unstaged_tracked,
    })
}

fn split_n_spaces(rec: &[u8], count: usize) -> Option<(Vec<&[u8]>, &[u8])> {
    let mut fields = Vec::with_capacity(count);
    let mut start = 0usize;
    for _ in 0..count {
        let rel = rec[start..].iter().position(|&b| b == b' ')?;
        fields.push(&rec[start..start + rel]);
        start += rel + 1;
    }
    Some((fields, &rec[start..]))
}

/// Parse `git diff --numstat -z -M` output, returning `(binary_paths, has_any_rename)`.
fn parse_numstat_z(bytes: &[u8]) -> (HashSet<Vec<u8>>, bool) {
    let mut binary_paths = HashSet::new();
    let mut has_rename = false;
    let mut tokens = bytes.split(|&b| b == 0).peekable();
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            continue;
        }
        let Some(first_tab) = token.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let rest1 = &token[first_tab + 1..];
        let Some(second_tab) = rest1.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let added = &token[..first_tab];
        let deleted = &rest1[..second_tab];
        let path_part = &rest1[second_tab + 1..];
        let is_binary = added == b"-" && deleted == b"-";
        if path_part.is_empty() {
            // Rename/copy format in `-z --numstat`: `<add>\t<del>\t\0<orig>\0<new>\0`
            has_rename = true;
            let _orig = tokens.next();
            if let Some(new_path) = tokens.next()
                && is_binary
            {
                binary_paths.insert(new_path.to_vec());
            }
        } else if is_binary {
            binary_paths.insert(path_part.to_vec());
        }
    }
    (binary_paths, has_rename)
}

fn detect_submodule_in_diff(text: &str) -> bool {
    text.lines().any(|line| {
        line.starts_with("-Subproject commit ")
            || line.starts_with("+Subproject commit ")
            || line.ends_with(" 160000")
            || line == "new file mode 160000"
            || line == "deleted file mode 160000"
    })
}

fn detect_rename_in_diff(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("rename from ") || line.starts_with("rename to "))
}

#[derive(Debug, Clone)]
pub struct GitStatusOutcome {
    pub repo: GitRepoInfo,
    pub entries: Vec<GitStatusEntry>,
    pub complete: bool,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub submodule: bool,
    pub renamed: bool,
}

#[derive(Debug, Clone)]
pub struct GitDiffOutcome {
    pub repo: GitRepoInfo,
    pub baseline: String,
    pub content_kind: GitContentKind,
    pub content: Option<String>,
    pub size_bytes: u64,
    pub complete: bool,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub digest: Option<String>,
    pub binary: bool,
    pub submodule: bool,
    pub renamed: bool,
}

#[derive(Default)]
struct ConcurrencyState {
    global_active: usize,
    per_session: HashMap<String, usize>,
}

struct GitConcurrencyTracker {
    state: Mutex<ConcurrencyState>,
    max_per_session: usize,
    max_global: usize,
}

impl GitConcurrencyTracker {
    fn new(max_per_session: usize, max_global: usize) -> Self {
        Self {
            state: Mutex::new(ConcurrencyState::default()),
            max_per_session,
            max_global,
        }
    }

    fn try_acquire(self: &Arc<Self>, session_id: &str) -> Option<GitWorkPermit> {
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
        Some(GitWorkPermit {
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

struct GitWorkPermit {
    tracker: Arc<GitConcurrencyTracker>,
    session_id: String,
}

impl Drop for GitWorkPermit {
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

fn pin_roots(dirs: &[PathBuf]) -> Vec<PinnedAllowedRoot> {
    dirs.iter()
        .filter_map(|dir| PinnedAllowedRoot::open(dir).ok())
        .collect()
}

#[cfg(test)]
type TestHook = Arc<dyn Fn() + Send + Sync>;

/// Daemon-side safe read-only Git status/diff service bound to paired identity,
/// configured instances (with workspace & Git metadata roots pinned at startup),
/// and persisted local `chat.sqlite` session bindings. Never launches any Agent.
pub struct GitService {
    environment_id: String,
    paired_system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    definitions: Vec<InstanceDef>,
    pinned_workspace_roots: HashMap<String, Vec<PinnedAllowedRoot>>,
    pinned_metadata_roots: HashMap<String, Vec<PinnedAllowedRoot>>,
    chat: Arc<ChatService>,
    concurrency: Arc<GitConcurrencyTracker>,
    git_binary: PathBuf,
    max_serialized_bytes: usize,
    max_diff_bytes: usize,
    max_status_entries: usize,
    request_timeout: Duration,
    #[cfg(test)]
    proc_root: PathBuf,
    #[cfg(test)]
    after_validate_hook: Option<TestHook>,
    #[cfg(test)]
    after_reverify_hook: Option<TestHook>,
}

impl GitService {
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
        let pinned_workspace_roots: HashMap<String, Vec<PinnedAllowedRoot>> = definitions
            .iter()
            .map(|def| (def.id.clone(), pin_roots(&def.allowed_directories)))
            .collect();
        let pinned_metadata_roots: HashMap<String, Vec<PinnedAllowedRoot>> = definitions
            .iter()
            .map(|def| {
                let mut combined = def.allowed_directories.clone();
                combined.extend(def.allowed_git_metadata_roots.iter().cloned());
                (def.id.clone(), pin_roots(&combined))
            })
            .collect();
        Self {
            environment_id: environment_id.into(),
            paired_system_account: paired,
            actual_account,
            account_error,
            definitions,
            pinned_workspace_roots,
            pinned_metadata_roots,
            chat,
            concurrency: Arc::new(GitConcurrencyTracker::new(
                GIT_MAX_CONCURRENT_PER_SESSION,
                GIT_MAX_CONCURRENT_GLOBAL,
            )),
            git_binary: PathBuf::from(DEFAULT_GIT_BINARY),
            max_serialized_bytes: GIT_RESPONSE_MAX_BYTES,
            max_diff_bytes: GIT_DIFF_MAX_BYTES,
            max_status_entries: GIT_STATUS_MAX_ENTRIES,
            request_timeout: Duration::from_secs(GIT_REQUEST_TIMEOUT_SECS),
            #[cfg(test)]
            proc_root: "/proc".into(),
            #[cfg(test)]
            after_validate_hook: None,
            #[cfg(test)]
            after_reverify_hook: None,
        }
    }

    #[cfg(test)]
    fn with_after_validate_hook(mut self, hook: TestHook) -> Self {
        self.after_validate_hook = Some(hook);
        self
    }

    #[cfg(test)]
    fn with_after_reverify_hook(mut self, hook: TestHook) -> Self {
        self.after_reverify_hook = Some(hook);
        self
    }

    pub fn with_git_binary(mut self, binary: PathBuf) -> Self {
        self.git_binary = binary;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_max_diff_bytes(mut self, max_bytes: usize) -> Self {
        self.max_diff_bytes = max_bytes;
        self
    }

    pub fn with_max_status_entries(mut self, max_entries: usize) -> Self {
        self.max_status_entries = max_entries;
        self
    }

    pub fn with_max_serialized_bytes(mut self, max_bytes: usize) -> Self {
        self.max_serialized_bytes = max_bytes;
        self
    }

    pub fn with_concurrency_limits(mut self, max_per_session: usize, max_global: usize) -> Self {
        self.concurrency = Arc::new(GitConcurrencyTracker::new(max_per_session, max_global));
        self
    }

    pub fn active_worker_counts(&self, session_id: &str) -> (usize, usize) {
        self.concurrency.counts(session_id)
    }

    fn error_response(
        &self,
        request: &GitRequest,
        connection_generation: u64,
        error: &'static str,
    ) -> GitResponse {
        GitResponse {
            message_type: GIT_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            session_id: request.session_id.clone(),
            environment_id: request.environment_id.clone(),
            instance_id: request.instance_id.clone(),
            connection_generation,
            root: request.root.clone(),
            action: request.action.clone(),
            path: request.path.clone(),
            scope: request.scope,
            ok: false,
            complete: false,
            truncated: false,
            truncation_reason: None,
            content_kind: None,
            repo: None,
            baseline: None,
            status_entries: Vec::new(),
            content: None,
            size_bytes: None,
            digest: None,
            binary: false,
            submodule: false,
            renamed: false,
            error: Some(error.to_owned()),
        }
    }

    fn enforce_serialized_limit(
        &self,
        request: &GitRequest,
        connection_generation: u64,
        response: GitResponse,
    ) -> GitResponse {
        match serde_json::to_vec(&response) {
            Ok(bytes) if bytes.len() <= self.max_serialized_bytes => response,
            _ => self.error_response(request, connection_generation, "response_too_large"),
        }
    }

    pub async fn handle(
        &self,
        request: GitRequest,
        current_server_generation: Option<u64>,
    ) -> GitResponse {
        let effective_generation = current_server_generation
            .filter(|generation| *generation > 0)
            .unwrap_or(request.expected_generation);

        #[cfg(not(target_os = "linux"))]
        {
            return self.error_response(&request, effective_generation, "unsupported_platform");
        }

        if request.message_type != GIT_REQUEST_TYPE
            || !is_valid_chat_request_id(&request.request_id)
            || request.session_id.is_empty()
            || !is_valid_instance_id(&request.instance_id)
            || !matches!(request.action.as_str(), GIT_ACTION_STATUS | GIT_ACTION_DIFF)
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

        // Verify persisted Daemon-local session binding in `chat.sqlite` (no Agent launch).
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

        let is_status = request.action == GIT_ACTION_STATUS;
        if is_status {
            if !request.path.is_empty() || request.scope.is_some() {
                return self.error_response(&request, effective_generation, "invalid_request");
            }
        } else {
            if request.scope.is_none() {
                return self.error_response(&request, effective_generation, "invalid_request");
            }
            if let Err(code) = validate_relative_file_path(&request.path, true) {
                return self.error_response(&request, effective_generation, code);
            }
        }

        let pinned_workspace_roots = self
            .pinned_workspace_roots
            .get(&instance.id)
            .cloned()
            .unwrap_or_default();
        let pinned_metadata_roots = self
            .pinned_metadata_roots
            .get(&instance.id)
            .cloned()
            .unwrap_or_default();
        if pinned_workspace_roots.is_empty() || pinned_metadata_roots.is_empty() {
            return self.error_response(&request, effective_generation, "invalid_directory");
        }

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
        let scope = request.scope;
        let git_binary = self.git_binary.clone();
        let max_diff_bytes = self.max_diff_bytes;
        let max_status_entries = self.max_status_entries;
        let timeout_dur = self.request_timeout;
        let worker_cancelled = Arc::clone(&cancelled);
        #[cfg(test)]
        let after_validate_hook = self.after_validate_hook.clone();
        #[cfg(test)]
        let after_reverify_hook = self.after_reverify_hook.clone();

        let task = tokio::task::spawn_blocking(move || {
            let _held_permit = permit;
            let deadline = Instant::now() + timeout_dur;
            #[cfg(target_os = "linux")]
            {
                let repo = linux_git::resolve_and_validate_repo(
                    &root_path,
                    &pinned_workspace_roots,
                    &pinned_metadata_roots,
                    deadline,
                    &worker_cancelled,
                )?;
                #[cfg(test)]
                if let Some(hook) = after_validate_hook {
                    hook();
                }
                let exec_ctx = GitExecCtx {
                    git_binary: &git_binary,
                    deadline,
                    cancelled: &worker_cancelled,
                    #[cfg(test)]
                    after_reverify_hook: after_reverify_hook.as_ref(),
                };
                if is_status {
                    execute_git_status(&exec_ctx, &repo, max_status_entries)
                        .map(GitOpOutcome::Status)
                } else {
                    execute_git_diff(
                        &exec_ctx,
                        &repo,
                        scope.expect("scope validated above"),
                        &rel_path,
                        max_diff_bytes,
                    )
                    .map(GitOpOutcome::Diff)
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (
                    root_path,
                    rel_path,
                    scope,
                    git_binary,
                    max_diff_bytes,
                    max_status_entries,
                    deadline,
                    worker_cancelled,
                    pinned_workspace_roots,
                    pinned_metadata_roots,
                );
                Err(GitOpError::UnsupportedPlatform)
            }
        });

        // Give the blocking worker a small margin after its internal deadline to
        // kill the process group and reap the child cleanly before timing out the await.
        let await_timeout = self.request_timeout + Duration::from_millis(250);
        let outcome = match tokio::time::timeout(await_timeout, task).await {
            Ok(Ok(Ok(outcome))) => outcome,
            Ok(Ok(Err(err))) => {
                return self.error_response(&request, effective_generation, err.as_code());
            }
            Ok(Err(_)) => {
                return self.error_response(&request, effective_generation, "git_failed");
            }
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                return self.error_response(&request, effective_generation, "timeout");
            }
        };

        let response = match outcome {
            GitOpOutcome::Status(status) => GitResponse {
                message_type: GIT_RESPONSE_TYPE.to_owned(),
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                environment_id: request.environment_id.clone(),
                instance_id: request.instance_id.clone(),
                connection_generation: effective_generation,
                root: request.root.clone(),
                action: request.action.clone(),
                path: String::new(),
                scope: None,
                ok: true,
                complete: status.complete,
                truncated: status.truncated,
                truncation_reason: status.truncation_reason,
                content_kind: Some(GitContentKind::GitStatus),
                repo: Some(status.repo),
                baseline: None,
                status_entries: status.entries,
                content: None,
                size_bytes: None,
                digest: None,
                binary: false,
                submodule: status.submodule,
                renamed: status.renamed,
                error: None,
            },
            GitOpOutcome::Diff(diff) => GitResponse {
                message_type: GIT_RESPONSE_TYPE.to_owned(),
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                environment_id: request.environment_id.clone(),
                instance_id: request.instance_id.clone(),
                connection_generation: effective_generation,
                root: request.root.clone(),
                action: request.action.clone(),
                path: request.path.clone(),
                scope: request.scope,
                ok: true,
                complete: diff.complete,
                truncated: diff.truncated,
                truncation_reason: diff.truncation_reason,
                content_kind: Some(diff.content_kind),
                repo: Some(diff.repo),
                baseline: Some(diff.baseline),
                status_entries: Vec::new(),
                content: diff.content,
                size_bytes: Some(diff.size_bytes),
                digest: diff.digest,
                binary: diff.binary,
                submodule: diff.submodule,
                renamed: diff.renamed,
                error: None,
            },
        };

        self.enforce_serialized_limit(&request, effective_generation, response)
    }
}

enum GitOpOutcome {
    Status(GitStatusOutcome),
    Diff(GitDiffOutcome),
}

/// Sanitized secondary-reference verification failure categories. They fold
/// onto the existing `ChatAck.error` whitelist and never leak paths, contents,
/// native ids, stderr or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferenceVerifyError {
    InvalidRequest,
    RequestConflict,
    QueryFailed,
}

impl ReferenceVerifyError {
    pub(crate) fn ack_code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::RequestConflict => "request_conflict",
            Self::QueryFailed => "query_failed",
        }
    }
}

fn file_reference_error(error: FileOpError) -> ReferenceVerifyError {
    match error {
        FileOpError::PermissionDenied
        | FileOpError::SymlinkNotAllowed
        | FileOpError::NonRegularFile
        | FileOpError::NotADirectory => ReferenceVerifyError::InvalidRequest,
        FileOpError::InvalidDirectory | FileOpError::FileNotFound => {
            ReferenceVerifyError::RequestConflict
        }
        FileOpError::Unreadable | FileOpError::Cancelled | FileOpError::UnsupportedPlatform => {
            ReferenceVerifyError::QueryFailed
        }
    }
}

fn git_reference_error(error: GitOpError) -> ReferenceVerifyError {
    match error {
        GitOpError::NotAGitRepository
        | GitOpError::GitMetadataOutsideRoot
        | GitOpError::GitConfigForbidden
        | GitOpError::SymlinkNotAllowed
        | GitOpError::PermissionDenied
        | GitOpError::InvalidGitMetadata => ReferenceVerifyError::InvalidRequest,
        GitOpError::InvalidDirectory => ReferenceVerifyError::RequestConflict,
        GitOpError::GitUnavailable
        | GitOpError::GitFailed
        | GitOpError::Timeout
        | GitOpError::UnsupportedPlatform => ReferenceVerifyError::QueryFailed,
    }
}

/// Acyclic, read-only verification engine shared by ChatService with the same
/// pinned-root and Git primitives used by FileService/GitService. It never
/// holds or references `Arc<ChatService>`.
pub(crate) struct ReferenceVerificationEngine {
    definitions: Vec<InstanceDef>,
    pinned_workspace_roots: HashMap<String, Vec<PinnedAllowedRoot>>,
    pinned_metadata_roots: HashMap<String, Vec<PinnedAllowedRoot>>,
    git_binary: PathBuf,
    file_timeout: Duration,
    git_timeout: Duration,
    concurrency: Arc<GitConcurrencyTracker>,
}

impl ReferenceVerificationEngine {
    pub(crate) fn new(definitions: Vec<InstanceDef>) -> Self {
        let pinned_workspace_roots: HashMap<String, Vec<PinnedAllowedRoot>> = definitions
            .iter()
            .map(|def| (def.id.clone(), pin_roots(&def.allowed_directories)))
            .collect();
        let pinned_metadata_roots: HashMap<String, Vec<PinnedAllowedRoot>> = definitions
            .iter()
            .map(|def| {
                let mut combined = def.allowed_directories.clone();
                combined.extend(def.allowed_git_metadata_roots.iter().cloned());
                (def.id.clone(), pin_roots(&combined))
            })
            .collect();
        Self {
            definitions,
            pinned_workspace_roots,
            pinned_metadata_roots,
            git_binary: PathBuf::from(DEFAULT_GIT_BINARY),
            file_timeout: Duration::from_secs(clowder_protocol::FILE_REQUEST_TIMEOUT_SECS),
            git_timeout: Duration::from_secs(clowder_protocol::GIT_REQUEST_TIMEOUT_SECS),
            concurrency: Arc::new(GitConcurrencyTracker::new(
                FILE_MAX_CONCURRENT_PER_SESSION.min(GIT_MAX_CONCURRENT_PER_SESSION),
                FILE_MAX_CONCURRENT_GLOBAL.min(GIT_MAX_CONCURRENT_GLOBAL),
            )),
        }
    }

    pub(crate) fn with_git_binary(mut self, binary: PathBuf) -> Self {
        self.git_binary = binary;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_concurrency_limits(
        mut self,
        max_per_session: usize,
        max_global: usize,
    ) -> Self {
        self.concurrency = Arc::new(GitConcurrencyTracker::new(max_per_session, max_global));
        self
    }

    #[cfg(test)]
    pub(crate) fn active_worker_counts(&self, session_id: &str) -> (usize, usize) {
        self.concurrency.counts(session_id)
    }

    pub(crate) async fn verify_file_reference(
        &self,
        instance_id: &str,
        session_id: &str,
        canonical_root: &Path,
        path: &str,
        expected_digest: &str,
        remaining_budget: Duration,
    ) -> Result<(), ReferenceVerifyError> {
        if self
            .definitions
            .iter()
            .all(|definition| definition.id != instance_id)
        {
            return Err(ReferenceVerifyError::RequestConflict);
        }
        if validate_relative_file_path(path, false).is_err() {
            return Err(ReferenceVerifyError::InvalidRequest);
        }
        let pinned_roots = self
            .pinned_workspace_roots
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        if pinned_roots.is_empty() {
            return Err(ReferenceVerifyError::QueryFailed);
        }
        let Some(permit) = self.concurrency.try_acquire(session_id) else {
            return Err(ReferenceVerifyError::QueryFailed);
        };
        let root = canonical_root.to_path_buf();
        let relative = path.to_owned();
        let expected = expected_digest.to_owned();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
        let worker = Arc::clone(&cancelled);
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if worker.load(Ordering::Acquire) {
                return Err(ReferenceVerifyError::QueryFailed);
            }
            let outcome = crate::files::safe_read_file_pinned(
                &root,
                &pinned_roots,
                &relative,
                clowder_protocol::FILE_READ_MAX_BYTES,
                &worker,
            )
            .map_err(file_reference_error)?;
            match outcome {
                crate::files::ReadFileOutcome::Text {
                    complete,
                    truncated,
                    digest,
                    ..
                } if complete && !truncated => match digest {
                    Some(digest) if digest == expected => Ok(()),
                    Some(_) => Err(ReferenceVerifyError::RequestConflict),
                    None => Err(ReferenceVerifyError::InvalidRequest),
                },
                crate::files::ReadFileOutcome::Text { .. }
                | crate::files::ReadFileOutcome::Binary { .. }
                | crate::files::ReadFileOutcome::InvalidUtf8 { .. } => {
                    Err(ReferenceVerifyError::InvalidRequest)
                }
            }
        });
        let timeout = remaining_budget.min(self.file_timeout);
        match tokio::time::timeout(timeout, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ReferenceVerifyError::QueryFailed),
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                Err(ReferenceVerifyError::QueryFailed)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn verify_diff_reference(
        &self,
        instance_id: &str,
        session_id: &str,
        canonical_root: &Path,
        scope: GitDiffScope,
        path: &str,
        expected_baseline: &str,
        expected_digest: &str,
        remaining_budget: Duration,
    ) -> Result<(), ReferenceVerifyError> {
        if self
            .definitions
            .iter()
            .all(|definition| definition.id != instance_id)
        {
            return Err(ReferenceVerifyError::RequestConflict);
        }
        if expected_baseline != scope.baseline_str()
            || validate_relative_file_path(path, true).is_err()
        {
            return Err(ReferenceVerifyError::InvalidRequest);
        }
        let pinned_workspace_roots = self
            .pinned_workspace_roots
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        let pinned_metadata_roots = self
            .pinned_metadata_roots
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        if pinned_workspace_roots.is_empty() || pinned_metadata_roots.is_empty() {
            return Err(ReferenceVerifyError::QueryFailed);
        }
        let Some(permit) = self.concurrency.try_acquire(session_id) else {
            return Err(ReferenceVerifyError::QueryFailed);
        };
        let root = canonical_root.to_path_buf();
        let relative = path.to_owned();
        let expected = expected_digest.to_owned();
        let baseline = expected_baseline.to_owned();
        let git_binary = self.git_binary.clone();
        let timeout_dur = remaining_budget.min(self.git_timeout);
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
        let worker = Arc::clone(&cancelled);
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let deadline = Instant::now() + timeout_dur;
            #[cfg(target_os = "linux")]
            {
                let repo = linux_git::resolve_and_validate_repo(
                    &root,
                    &pinned_workspace_roots,
                    &pinned_metadata_roots,
                    deadline,
                    &worker,
                )
                .map_err(git_reference_error)?;
                let ctx = GitExecCtx {
                    git_binary: &git_binary,
                    deadline,
                    cancelled: &worker,
                    #[cfg(test)]
                    after_reverify_hook: None,
                };
                let diff = execute_git_diff(
                    &ctx,
                    &repo,
                    scope,
                    &relative,
                    clowder_protocol::GIT_DIFF_MAX_BYTES,
                )
                .map_err(git_reference_error)?;
                if !diff.complete
                    || diff.truncated
                    || diff.content_kind != GitContentKind::Diff
                    || diff.binary
                    || diff.baseline != baseline
                {
                    return Err(ReferenceVerifyError::InvalidRequest);
                }
                match diff.digest {
                    Some(digest) if digest == expected => Ok(()),
                    Some(_) => Err(ReferenceVerifyError::RequestConflict),
                    None => Err(ReferenceVerifyError::InvalidRequest),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (
                    root,
                    relative,
                    expected,
                    baseline,
                    git_binary,
                    timeout_dur,
                    worker,
                    deadline,
                    pinned_workspace_roots,
                    pinned_metadata_roots,
                );
                Err(ReferenceVerifyError::QueryFailed)
            }
        });
        let await_timeout =
            (timeout_dur + Duration::from_millis(250)).min(remaining_budget.max(Duration::ZERO));
        match tokio::time::timeout(await_timeout, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ReferenceVerifyError::QueryFailed),
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                Err(ReferenceVerifyError::QueryFailed)
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct GitExecCtx<'a> {
    git_binary: &'a Path,
    deadline: Instant,
    cancelled: &'a AtomicBool,
    #[cfg(test)]
    after_reverify_hook: Option<&'a TestHook>,
}

#[cfg(target_os = "linux")]
fn execute_git_status(
    ctx: &GitExecCtx<'_>,
    repo: &linux_git::ValidatedGitRepo,
    max_entries: usize,
) -> Result<GitStatusOutcome, GitOpError> {
    use std::ffi::OsString;
    let args: Vec<OsString> = vec![
        "status".into(),
        "--porcelain=v2".into(),
        "-z".into(),
        "--untracked-files=all".into(),
        "--branch".into(),
        "--ignore-submodules=dirty".into(),
    ];
    let run = linux_git::run_git_command(
        ctx.git_binary,
        repo,
        &args,
        MAX_STATUS_STDOUT_BYTES,
        ctx.deadline,
        ctx.cancelled,
        #[cfg(test)]
        ctx.after_reverify_hook,
    )?;
    if !run.truncated_output && run.exit_code != Some(0) {
        return Err(GitOpError::GitFailed);
    }

    let mut parsed = parse_porcelain_v2_z(&run.stdout, max_entries, run.truncated_output)?;

    // Detect binary files among staged/unstaged tracked changes using `--numstat -z`.
    let mut binary_paths: HashSet<Vec<u8>> = HashSet::new();
    if parsed.has_staged {
        let staged_args: Vec<OsString> = vec![
            "diff".into(),
            "--cached".into(),
            "-M".into(),
            "--numstat".into(),
            "-z".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--ignore-submodules=dirty".into(),
        ];
        let numstat = linux_git::run_git_command(
            ctx.git_binary,
            repo,
            &staged_args,
            MAX_NUMSTAT_STDOUT_BYTES,
            ctx.deadline,
            ctx.cancelled,
            #[cfg(test)]
            None,
        )?;
        if !numstat.truncated_output && numstat.exit_code == Some(0) {
            let (bins, _) = parse_numstat_z(&numstat.stdout);
            binary_paths.extend(bins);
        }
    }
    if parsed.has_unstaged_tracked {
        let unstaged_args: Vec<OsString> = vec![
            "diff".into(),
            "-M".into(),
            "--numstat".into(),
            "-z".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
            "--ignore-submodules=dirty".into(),
        ];
        let numstat = linux_git::run_git_command(
            ctx.git_binary,
            repo,
            &unstaged_args,
            MAX_NUMSTAT_STDOUT_BYTES,
            ctx.deadline,
            ctx.cancelled,
            #[cfg(test)]
            None,
        )?;
        if !numstat.truncated_output && numstat.exit_code == Some(0) {
            let (bins, _) = parse_numstat_z(&numstat.stdout);
            binary_paths.extend(bins);
        }
    }

    let mut entries = Vec::with_capacity(parsed.entries.len());
    let mut any_submodule = false;
    let mut any_renamed = false;
    for (raw_path, mut entry) in parsed.entries.drain(..) {
        if binary_paths.contains(&raw_path) {
            entry.binary = true;
        }
        if entry.submodule {
            any_submodule = true;
        }
        if entry.renamed {
            any_renamed = true;
        }
        entries.push(entry);
    }

    let clean = entries.is_empty() && !parsed.truncated;
    let truncation_reason = parsed.truncated.then(|| "max_entries".to_owned());

    Ok(GitStatusOutcome {
        repo: GitRepoInfo {
            is_worktree: repo.is_worktree,
            branch: parsed.branch,
            head_oid: parsed.head_oid,
            unborn: parsed.unborn,
            clean,
        },
        entries,
        complete: !parsed.truncated,
        truncated: parsed.truncated,
        truncation_reason,
        submodule: any_submodule,
        renamed: any_renamed,
    })
}

#[cfg(target_os = "linux")]
fn execute_git_diff(
    ctx: &GitExecCtx<'_>,
    repo: &linux_git::ValidatedGitRepo,
    scope: GitDiffScope,
    rel_path: &str,
    max_diff_bytes: usize,
) -> Result<GitDiffOutcome, GitOpError> {
    use std::ffi::OsString;

    // 1. Collect branch/HEAD info without scanning untracked files.
    let head_args: Vec<OsString> = vec![
        "status".into(),
        "--porcelain=v2".into(),
        "-z".into(),
        "--branch".into(),
        "--untracked-files=no".into(),
        "--ignore-submodules=dirty".into(),
    ];
    let head_run = linux_git::run_git_command(
        ctx.git_binary,
        repo,
        &head_args,
        MAX_STATUS_STDOUT_BYTES,
        ctx.deadline,
        ctx.cancelled,
        #[cfg(test)]
        None,
    )?;
    if !head_run.truncated_output && head_run.exit_code != Some(0) {
        return Err(GitOpError::GitFailed);
    }
    let head_parsed = parse_porcelain_v2_z(&head_run.stdout, 0, false)?;

    // 2. Run `--numstat -z` with fixed baseline and literal pathspec after `--`
    // to reliably detect binary files and renames.
    let mut numstat_args: Vec<OsString> = vec!["diff".into()];
    if scope == GitDiffScope::Staged {
        numstat_args.push("--cached".into());
    }
    numstat_args.extend([
        "-M".into(),
        "--numstat".into(),
        "-z".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--ignore-submodules=dirty".into(),
    ]);
    if !rel_path.is_empty() {
        numstat_args.push("--".into());
        numstat_args.push(OsString::from(rel_path));
    }
    let numstat_run = linux_git::run_git_command(
        ctx.git_binary,
        repo,
        &numstat_args,
        MAX_NUMSTAT_STDOUT_BYTES,
        ctx.deadline,
        ctx.cancelled,
        #[cfg(test)]
        None,
    )?;
    if !numstat_run.truncated_output && numstat_run.exit_code != Some(0) {
        return Err(GitOpError::GitFailed);
    }
    let (binary_paths, numstat_rename) = parse_numstat_z(&numstat_run.stdout);
    let numstat_binary = !binary_paths.is_empty();

    // 3. Run unified diff with fixed baseline, no-ext-diff/no-textconv/no-color,
    // and literal pathspec strictly after `--`.
    let mut diff_args: Vec<OsString> = vec!["diff".into()];
    if scope == GitDiffScope::Staged {
        diff_args.push("--cached".into());
    }
    diff_args.extend([
        "-M".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-color".into(),
        "--ignore-submodules=dirty".into(),
    ]);
    if !rel_path.is_empty() {
        diff_args.push("--".into());
        diff_args.push(OsString::from(rel_path));
    }
    let diff_run = linux_git::run_git_command(
        ctx.git_binary,
        repo,
        &diff_args,
        max_diff_bytes,
        ctx.deadline,
        ctx.cancelled,
        #[cfg(test)]
        ctx.after_reverify_hook,
    )?;
    if !diff_run.truncated_output && diff_run.exit_code != Some(0) {
        return Err(GitOpError::GitFailed);
    }

    let was_truncated = diff_run.truncated_output || diff_run.stdout.len() > max_diff_bytes;
    let size_bytes = u64::try_from(diff_run.stdout.len()).unwrap_or(u64::MAX);
    let slice = if diff_run.stdout.len() > max_diff_bytes {
        &diff_run.stdout[..max_diff_bytes]
    } else {
        &diff_run.stdout[..]
    };

    let has_nul = slice.contains(&0);
    let is_binary = numstat_binary || has_nul;

    let baseline = scope.baseline_str().to_owned();

    if is_binary {
        let submodule = std::str::from_utf8(slice).is_ok_and(detect_submodule_in_diff);
        let renamed = numstat_rename || std::str::from_utf8(slice).is_ok_and(detect_rename_in_diff);
        return Ok(GitDiffOutcome {
            repo: GitRepoInfo {
                is_worktree: repo.is_worktree,
                branch: head_parsed.branch,
                head_oid: head_parsed.head_oid,
                unborn: head_parsed.unborn,
                clean: false,
            },
            baseline,
            content_kind: GitContentKind::Binary,
            content: None,
            size_bytes,
            complete: false,
            truncated: was_truncated,
            truncation_reason: was_truncated.then(|| "max_bytes".to_owned()),
            digest: None,
            binary: true,
            submodule,
            renamed,
        });
    }

    match std::str::from_utf8(slice) {
        Ok(text) => {
            let submodule = detect_submodule_in_diff(text);
            let renamed = numstat_rename || detect_rename_in_diff(text);
            let clean = text.is_empty() && !was_truncated;
            if was_truncated {
                Ok(GitDiffOutcome {
                    repo: GitRepoInfo {
                        is_worktree: repo.is_worktree,
                        branch: head_parsed.branch,
                        head_oid: head_parsed.head_oid,
                        unborn: head_parsed.unborn,
                        clean: false,
                    },
                    baseline,
                    content_kind: GitContentKind::Diff,
                    content: Some(text.to_owned()),
                    size_bytes,
                    complete: false,
                    truncated: true,
                    truncation_reason: Some("max_bytes".to_owned()),
                    digest: None,
                    binary: false,
                    submodule,
                    renamed,
                })
            } else {
                Ok(GitDiffOutcome {
                    repo: GitRepoInfo {
                        is_worktree: repo.is_worktree,
                        branch: head_parsed.branch,
                        head_oid: head_parsed.head_oid,
                        unborn: head_parsed.unborn,
                        clean,
                    },
                    baseline,
                    content_kind: GitContentKind::Diff,
                    content: Some(text.to_owned()),
                    size_bytes,
                    complete: true,
                    truncated: false,
                    truncation_reason: None,
                    digest: Some(sha256_hex(text.as_bytes())),
                    binary: false,
                    submodule,
                    renamed,
                })
            }
        }
        Err(err) => {
            if was_truncated && err.error_len().is_none() {
                let prefix = std::str::from_utf8(&slice[..err.valid_up_to()])
                    .expect("valid_up_to prefix must be valid UTF-8")
                    .to_owned();
                let submodule = detect_submodule_in_diff(&prefix);
                let renamed = numstat_rename || detect_rename_in_diff(&prefix);
                Ok(GitDiffOutcome {
                    repo: GitRepoInfo {
                        is_worktree: repo.is_worktree,
                        branch: head_parsed.branch,
                        head_oid: head_parsed.head_oid,
                        unborn: head_parsed.unborn,
                        clean: false,
                    },
                    baseline,
                    content_kind: GitContentKind::Diff,
                    content: Some(prefix),
                    size_bytes,
                    complete: false,
                    truncated: true,
                    truncation_reason: Some("max_bytes".to_owned()),
                    digest: None,
                    binary: false,
                    submodule,
                    renamed,
                })
            } else {
                Ok(GitDiffOutcome {
                    repo: GitRepoInfo {
                        is_worktree: repo.is_worktree,
                        branch: head_parsed.branch,
                        head_oid: head_parsed.head_oid,
                        unborn: head_parsed.unborn,
                        clean: false,
                    },
                    baseline,
                    content_kind: GitContentKind::InvalidUtf8,
                    content: None,
                    size_bytes,
                    complete: false,
                    truncated: was_truncated,
                    truncation_reason: was_truncated.then(|| "max_bytes".to_owned()),
                    digest: None,
                    binary: false,
                    submodule: false,
                    renamed: numstat_rename,
                })
            }
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn config_scanner_allows_clean_standard_repo_config() {
        let cfg = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n[extensions]\n\tworktreeConfig = true\n[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n";
        assert_eq!(scan_git_config_bytes(cfg), Ok(()));
    }

    #[test]
    fn config_scanner_rejects_dangerous_keys_and_obfuscated_syntax() {
        let cases: &[&[u8]] = &[
            b"[include]\n\tpath = /tmp/evil.cfg\n",
            b"[includeIf \"gitdir:/tmp/\"]\n\tpath = /tmp/evil.cfg\n",
            b"[includeIf.gitdir:/tmp/]\n\tpath = /tmp/evil.cfg\n",
            b"[filter \"lfs\"]\n\tclean = /tmp/evil\n",
            b"[filter.evil]\n\tsmudge = /tmp/evil\n",
            b"[core]\n\tfsmonitor = /tmp/evil\n",
            b"[core]\n\tfsmonitor\n",
            b"[core] fsmonitor = /tmp/evil\n",
            b"[core]\n\thooksPath = /tmp/hooks\n",
            b"[core]\n\tpager = /tmp/evil\n",
            b"[core]\n\tsshCommand = /tmp/evil\n",
            b"[core]\n\tattributesFile = /etc/passwd\n",
            b"[core]\n\texcludesFile = /etc/passwd\n",
            b"[core]\n\tworktree = /tmp/other\n",
            b"[core]\n\tbare = true\n",
            b"[diff]\n\texternal = /tmp/evil\n",
            b"[diff \"pdf\"]\n\ttextconv = /tmp/evil\n",
            b"[diff.pdf]\n\ttextconv = /tmp/evil\n",
            b"[pager]\n\tdiff = /tmp/evil\n",
            b"[credential]\n\thelper = !/tmp/evil\n",
            b"[merge \"custom\"]\n\tdriver = /tmp/evil\n",
            b"[core]\n\tbad = \"unterminated\n",
            b"orphan = true\n",
            b"[core]\n\tkey = val\0nul\n",
        ];
        for (idx, cfg) in cases.iter().enumerate() {
            assert_eq!(
                scan_git_config_bytes(cfg),
                Err(GitOpError::GitConfigForbidden),
                "case {idx} should be rejected"
            );
        }
    }

    #[test]
    fn numstat_z_parser_handles_normal_binary_and_renamed_binary() {
        let raw = b"3\t1\tsrc/lib.rs\0-\t-\tbin.dat\0-\t-\t\0old.png\0new.png\0";
        let (bins, has_rename) = parse_numstat_z(raw);
        assert!(has_rename);
        assert!(bins.contains(b"bin.dat".as_slice()));
        assert!(bins.contains(b"new.png".as_slice()));
        assert!(!bins.contains(b"src/lib.rs".as_slice()));
    }

    #[test]
    fn porcelain_v2_z_parser_handles_invalid_utf8_without_lossy_decoding() {
        let raw = b"# branch.oid (initial)\0# branch.head main\0? bad\xffname.txt\0? ok.txt\0";
        let parsed = parse_porcelain_v2_z(raw, 100, false).unwrap();
        assert!(parsed.unborn);
        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert_eq!(parsed.entries.len(), 2);
        assert!(parsed.entries[0].1.invalid_utf8);
        assert_eq!(parsed.entries[0].1.path, None);
        assert!(!parsed.entries[1].1.invalid_utf8);
        assert_eq!(parsed.entries[1].1.path.as_deref(), Some("ok.txt"));
    }

    #[cfg(target_os = "linux")]
    mod toctou_unit_tests {
        use super::*;
        use clowder_protocol::validate_git_response;
        use rusqlite::{Connection, params};
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::process::Command;

        fn clean_git(dir: &Path, args: &[&str]) {
            let output = Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LC_ALL", "C")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
                .env("GIT_LITERAL_PATHSPECS", "1")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .expect("run clean git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        struct UnitGitFixture {
            _temp: tempfile::TempDir,
            allowed_dir: PathBuf,
            workspace: PathBuf,
            outside: PathBuf,
            account: String,
            environment_id: String,
            instance_id: String,
            session_id: String,
            chat: Arc<ChatService>,
            definitions: Vec<InstanceDef>,
        }

        impl UnitGitFixture {
            fn new(rel: &str) -> Self {
                let temp = tempfile::tempdir().unwrap();
                let state_dir = temp.path().join("state");
                std::fs::create_dir_all(&state_dir).unwrap();
                std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                let allowed_dir = temp.path().join("allowed");
                let workspace = allowed_dir.join(rel);
                let outside = temp.path().join("outside");
                let instance_root = temp.path().join("instance-root");
                std::fs::create_dir_all(&workspace).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::create_dir_all(&instance_root).unwrap();
                let workspace = std::fs::canonicalize(&workspace).unwrap();
                let allowed_dir = std::fs::canonicalize(&allowed_dir).unwrap();
                let outside = std::fs::canonicalize(&outside).unwrap();
                let account = current_system_account().unwrap();
                let environment_id = "env_unit_git".to_owned();
                let instance_id = "opencode-work".to_owned();
                let session_id = "ses_unit_git_1".to_owned();
                let definitions = vec![InstanceDef {
                    id: instance_id.clone(),
                    tool: "opencode".to_owned(),
                    args: Vec::new(),
                    env_allowlist: Vec::new(),
                    config_sources: Vec::new(),
                    binary: PathBuf::from("/bin/false"),
                    root: instance_root,
                    allowed_directories: vec![allowed_dir.clone()],
                    allowed_git_metadata_roots: Vec::new(),
                    system_account: Some(account.clone()),
                }];
                let chat = Arc::new(
                    ChatService::new(&environment_id, &account, definitions.clone(), &state_dir)
                        .unwrap(),
                );
                let conn = Connection::open(state_dir.join("chat.sqlite")).unwrap();
                conn.execute(
                    "INSERT INTO chat_sessions
                        (clowder_session_id, environment_id, instance_id, native_session_id,
                         directory, provider_id, model_id, variant, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'native_unused', ?4, 'litellm', 'glm--glm-5.4', 'default', 1, 1)",
                    params![
                        session_id,
                        environment_id,
                        instance_id,
                        workspace.to_str().unwrap()
                    ],
                )
                .unwrap();
                Self {
                    _temp: temp,
                    allowed_dir,
                    workspace,
                    outside,
                    account,
                    environment_id,
                    instance_id,
                    session_id,
                    chat,
                    definitions,
                }
            }

            fn service(&self) -> GitService {
                GitService::new(
                    &self.environment_id,
                    &self.account,
                    self.definitions.clone(),
                    Arc::clone(&self.chat),
                )
            }

            fn status_req(&self, req_id: &str) -> GitRequest {
                GitRequest {
                    message_type: GIT_REQUEST_TYPE.into(),
                    request_id: req_id.into(),
                    session_id: self.session_id.clone(),
                    environment_id: self.environment_id.clone(),
                    instance_id: self.instance_id.clone(),
                    expected_system_account: self.account.clone(),
                    expected_generation: 1,
                    root: self.workspace.to_str().unwrap().to_owned(),
                    action: GIT_ACTION_STATUS.into(),
                    path: String::new(),
                    scope: None,
                }
            }

            fn diff_req(&self, req_id: &str, scope: GitDiffScope, path: &str) -> GitRequest {
                GitRequest {
                    message_type: GIT_REQUEST_TYPE.into(),
                    request_id: req_id.into(),
                    session_id: self.session_id.clone(),
                    environment_id: self.environment_id.clone(),
                    instance_id: self.instance_id.clone(),
                    expected_system_account: self.account.clone(),
                    expected_generation: 1,
                    root: self.workspace.to_str().unwrap().to_owned(),
                    action: GIT_ACTION_DIFF.into(),
                    path: path.into(),
                    scope: Some(scope),
                }
            }
        }

        // Reuse the same checkout and its two verified versions. Lookup must
        // require the current checkout even with a complete, matching journal.
        async fn check_delivery_lookup(
            fx: &UnitGitFixture,
            mut probe: clowder_protocol::WorktreeProbe,
            current: &clowder_protocol::WorktreeVersion,
            previous: &clowder_protocol::WorktreeVersion,
        ) {
            use clowder_protocol::{DeliveryAction, DeliveryRequest, ReviewDelivery, ThreadOrigin};
            use std::fs::{self, File, OpenOptions};
            use std::io::Write;
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

            let state = fx._temp.path().join("state");
            let thread = "12345678-1234-1234-1234-123456789abc";
            probe.permit.session_id = "ses_delivery_001".into();
            probe.generation = 2;
            let p = &probe.permit;
            Connection::open(state.join("chat.sqlite"))
                .unwrap()
                .execute(
                    "INSERT INTO chat_sessions (clowder_session_id,environment_id,instance_id,
                 native_session_id,directory,provider_id,model_id,variant,created_at,updated_at)
                 VALUES (?,?,?,?,?,'offline','gpt-5.4','default',1,1)",
                    params![
                        p.session_id,
                        p.environment_id,
                        p.instance_id,
                        thread,
                        p.directory
                    ],
                )
                .unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            fx.chat
                .attach_bounded_outbound_for_sync_with_server_generation(tx, Some(2));
            let dir = state.join("implementation");
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let history = format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":thread,"cwd":"/repo","model_provider":"offline"}}),
                serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}})
            );
            OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(dir.join(format!("rollout-2026-01-01T00-00-00-{thread}.jsonl")))
                .unwrap()
                .write_all(history.as_bytes())
                .unwrap();
            let request = |version: &clowder_protocol::WorktreeVersion, operation: &str| {
                let delivery = ReviewDelivery {
                    origin: ThreadOrigin {
                        bytes: history.len(),
                        sha256: sha256_hex(history.as_bytes()),
                    },
                    task_id: "task".into(),
                    attempt_id: "attempt".into(),
                    revision: 3,
                    authority: 1,
                    generation: 1,
                    review: "review_operation_001".into(),
                    round: 1,
                    version: version.clone(),
                    submit: ReviewDelivery::continuation(p, operation, "finding"),
                };
                let hash = sha256_hex(&serde_json::to_vec(&(p, &delivery, thread)).unwrap());
                fs::write(
                    state.join(format!("delivery-{operation}")),
                    format!("{operation} {hash} 1\n{hash} 2\n"),
                )
                .unwrap();
                DeliveryRequest {
                    delivery,
                    probe: probe.clone(),
                    action: DeliveryAction::Lookup,
                }
            };
            let service = fx.service();
            let binary = File::open("/dev/null").unwrap();
            let lookup = async |r: &DeliveryRequest| {
                crate::codex::patch::deliver(&service, p, r, Some(2), &binary, &state, 0).await
            };
            let original = request(current, "delivery_operation_001");
            assert!(lookup(&original).await.is_some());
            assert!(
                lookup(&request(previous, "delivery_operation_002"))
                    .await
                    .is_none()
            );
            let saved = fx.allowed_dir.join("saved");
            fs::rename(&fx.workspace, &saved).unwrap();
            fs::create_dir(&fx.workspace).unwrap();
            assert!(lookup(&original).await.is_none());
            fs::remove_dir(&fx.workspace).unwrap();
            fs::rename(saved, &fx.workspace).unwrap();
            assert!(lookup(&original).await.is_some());
        }

        #[tokio::test]
        async fn binding_checks_the_registered_checkout_before_scoped_file_publication() {
            use clowder_protocol::{WorktreePermit, WorktreeProbe};
            use std::os::unix::fs::MetadataExt;
            let _guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            let fx = UnitGitFixture::new("work");
            let project = &fx.allowed_dir;
            std::fs::set_permissions(project, std::fs::Permissions::from_mode(0o700)).unwrap();
            let main = project.join("main");
            clean_git(project, &["init", "-b", "main", "main"]);
            std::fs::write(main.join("file"), "base").unwrap();
            std::fs::write(main.join("main.rs"), "fn main() {}").unwrap();
            std::fs::write(main.join(".gitignore"), "*.tmp").unwrap();
            clean_git(&main, &["add", "."]);
            clean_git(&main, &["commit", "-m", "base"]);
            clean_git(&main, &["worktree", "add", "-b", "feat/42-demo", "../work"]);
            let common = main.join(".git");
            let git = common.join("worktrees/work");
            let directories = [project, &fx.workspace, &git, &common].map(|p| {
                let s = p.metadata().unwrap();
                (s.dev(), s.ino())
            });
            let permit = WorktreePermit {
                username: "alice".into(),
                repo: "demo/client".into(),
                repo_id: 99,
                isolated_linux: true,
                uid: project.metadata().unwrap().uid(),
                session_id: fx.session_id.clone(),
                system_account: fx.account.clone(),
                environment_id: fx.environment_id.clone(),
                instance_id: fx.instance_id.clone(),
                directory: fx.workspace.display().to_string(),
                project: project.display().to_string(),
                common_dir: common.display().to_string(),
                directories,
                config_sha256: sha256_hex(&std::fs::read(common.join("config")).unwrap()),
                branch: "feat/42-demo".into(),
            };
            let probe = WorktreeProbe {
                request_id: "binding_request_0001".into(),
                generation: 1,
                permit: permit.clone(),
            };
            let service = fx.service();
            let inspect =
                |request: WorktreeProbe| service.inspect_worktree(&permit, request, Some(1));
            let index = std::fs::read(git.join("index")).unwrap();
            let original = inspect(probe.clone()).await.unwrap();
            assert_eq!(original.head.len(), 40);
            assert_eq!(original.manifest.len(), 64);
            let sample = service.sample_resources(&permit, &probe, Some(1)).unwrap();
            assert!(sample.cpu_idle_percent <= 100 && sample.sampled_ms > 0);
            assert!(service.sample_resources(&permit, &probe, Some(2)).is_none());
            let during_sample = fx.service().with_after_validate_hook(Arc::new({
                let root = project.clone();
                move || {
                    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap()
                }
            }));
            let sample = during_sample.sample_resources(&permit, &probe, Some(1));
            assert_eq!(project.metadata().unwrap().mode() & 0o777, 0o755);
            assert!(sample.is_none());
            std::fs::set_permissions(project, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut local = permit.clone();
            local.session_id = "new".into();
            let scope = clowder_protocol::DevelopmentScope {
                codex_version: "0.179.0".into(),
                files: vec!["main.rs".into()],
            };
            let mut requested = clowder_protocol::DevelopmentProbe {
                probe: probe.clone(),
                scope: scope.clone(),
                authority: 2,
            };
            let authorize = |r| service.inspect_development(&local, &scope, r, Some(1));
            assert!(authorize(requested.clone()).await.is_none());
            requested.probe.permit.session_id = format!("dev_{}", "a".repeat(32));
            assert!(authorize(requested.clone()).await.is_none());
            local.instance_id = "codex-development".into();
            requested
                .probe
                .permit
                .instance_id
                .clone_from(&local.instance_id);
            let authorize = |r| service.inspect_development(&local, &scope, r, Some(1));
            assert!(authorize(requested.clone()).await == Some(original.clone()));
            {
                use clowder_protocol::{
                    TaskWorktreePermit, WorktreeAction, WorktreeIntent, WorktreeRequest,
                    WorktreeResult,
                };
                let grant = TaskWorktreePermit {
                    base: original.head.clone(),
                    tickets: vec![(42, 582), (43, 583), (44, 584), (45, 585), (46, 586)],
                };
                let state = tempfile::Builder::new()
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir()
                    .unwrap();
                let (_tx, cancel) = tokio::sync::watch::channel(false);
                let request = |number, action| {
                    let mut probe = requested.probe.clone();
                    probe.request_id = format!("inspect_worktree_{number}");
                    WorktreeRequest {
                        probe,
                        grant: grant.clone(),
                        number,
                        action,
                        intent: Some(WorktreeIntent {
                            operation_id: format!("create_worktree_{number}"),
                            task_id: format!("verified_task_id_{number}"),
                            attempt_id: format!("first_attempt_id_{number}"),
                            generation: 1,
                            authority: 3,
                            base: original.clone(),
                        }),
                    }
                };
                let send = |req| {
                    service
                        .task_worktree(&local, &grant, req, Some(1), state.path(), cancel.clone())
                        .result
                };
                // A moved, locked worktree can be offline and still own its path.
                clean_git(&main, &["worktree", "add", "-b", "held", "../holder"]);
                clean_git(
                    &main,
                    &["worktree", "move", "../holder", "../clowder-99-586"],
                );
                clean_git(&main, &["worktree", "lock", "../clowder-99-586"]);
                let pointer = common.join("worktrees/holder/gitdir");
                let relative = "../../../../clowder-99-586/.git\n";
                std::fs::write(&pointer, relative).unwrap();
                let offline = project.join("clowder-99-586");
                std::fs::rename(&offline, project.join("offline")).unwrap();
                for n in [42, 43] {
                    let create = request(n, WorktreeAction::Create);
                    let result = send(create.clone());
                    assert!(
                        matches!(result, Some(WorktreeResult::Created { .. })),
                        "{result:?}"
                    );
                    let tree = project.join(format!("clowder-99-{}", n + 540));
                    assert_eq!(
                        clean_git_stdout(&tree, &["rev-parse", "HEAD"]).trim(),
                        original.head
                    );
                    assert_eq!(clean_git_stdout(&tree, &["status", "--porcelain"]), "");
                    assert_eq!(send(create), result);
                    assert_eq!(send(request(n, WorktreeAction::Lookup)), result);
                }
                let writer = std::fs::File::open(state.path()).unwrap();
                writer.try_lock().unwrap();
                assert!(send(request(42, WorktreeAction::Lookup)).is_none());
                writer.unlock().unwrap();
                let first = project.join("clowder-99-582/file");
                std::fs::write(&first, "personal").unwrap();
                assert!(send(request(42, WorktreeAction::Lookup)).is_none());
                assert_eq!(std::fs::read_to_string(first).unwrap(), "personal");
                std::fs::create_dir(project.join("clowder-99-584")).unwrap();
                clean_git(&main, &["branch", "clowder-99-585"]);
                for n in [44, 45, 46] {
                    assert_eq!(
                        send(request(n, WorktreeAction::Create)),
                        Some(WorktreeResult::Conflict)
                    );
                }
                assert!(!offline.exists());
                assert!(!common.join("refs/heads/clowder-99-586").exists());
                assert_eq!(std::fs::read_to_string(pointer).unwrap(), relative);
                {
                    use clowder_protocol::{
                        ReleaseAction, ReleaseIntent, ReleaseRequest, ReleaseStatus,
                    };
                    use std::fs;
                    let name = "clowder-99-583";
                    let path = project.join(name);
                    let metadata = common.join("worktrees").join(name);
                    let lookup = request(43, WorktreeAction::Lookup);
                    let Some(WorktreeResult::Created { worktree, git_dir }) = send(lookup.clone())
                    else {
                        panic!()
                    };
                    let mut git = fx.service();
                    let processes = state.path().join("proc");
                    fs::create_dir(&processes).unwrap();
                    git.proc_root = processes.clone();
                    let release = |action| ReleaseRequest {
                        creation: lookup.clone(),
                        worktree,
                        git_dir,
                        action,
                    };
                    let run = |r| {
                        git.release_worktree(
                            &local,
                            &grant,
                            r,
                            Some(1),
                            state.path(),
                            cancel.clone(),
                        )
                        .status
                    };
                    let inspect = || run(release(ReleaseAction::Inspect));
                    fs::write(path.join("file"), "candidate").unwrap();
                    assert!(matches!(inspect(), ReleaseStatus::Changed));
                    clean_git(&path, &["add", "file"]);
                    let index = clean_git_stdout(&path, &["write-tree"]);
                    let tip = clean_git_stdout(
                        &path,
                        &[
                            "-c",
                            "user.name=Test",
                            "-c",
                            "user.email=test@example.com",
                            "commit-tree",
                            &index,
                            "-p",
                            &original.head,
                            "-m",
                            "candidate",
                        ],
                    );
                    clean_git(
                        &path,
                        &[
                            "-c",
                            "core.logAllRefUpdates=false",
                            "update-ref",
                            "refs/heads/clowder-99-583",
                            &tip,
                        ],
                    );
                    let ReleaseStatus::Clean(version) = inspect() else {
                        panic!("clean linked worktree")
                    };
                    assert_eq!(version.head, tip);
                    let intent = ReleaseIntent {
                        operation: "approved_release_43".into(),
                        generation: 1,
                        authority: 3,
                        revision: 3,
                        version,
                        delivery: "c".repeat(64),
                    };
                    let remove = || release(ReleaseAction::Remove(intent.clone()));
                    let mut other = remove();
                    other.worktree = permit.directories[1];
                    assert!(!matches!(run(other), ReleaseStatus::Removed));
                    fs::write(path.join("trace.tmp"), "evidence").unwrap();
                    assert!(matches!(inspect(), ReleaseStatus::Changed));
                    fs::remove_file(path.join("trace.tmp")).unwrap();
                    fs::write(metadata.join("locked"), "personal").unwrap();
                    assert!(!matches!(inspect(), ReleaseStatus::Clean(_)));
                    fs::remove_file(metadata.join("locked")).unwrap();
                    let pid = processes.join("77777777");
                    fs::create_dir(&pid).unwrap();
                    std::os::unix::fs::symlink(&path, pid.join("cwd")).unwrap();
                    assert!(matches!(inspect(), ReleaseStatus::Busy));
                    fs::remove_file(pid.join("cwd")).unwrap();
                    assert!(!matches!(inspect(), ReleaseStatus::Clean(_)));
                    fs::remove_dir(pid).unwrap();
                    let old = project.join("old");
                    fs::rename(&path, &old).unwrap();
                    fs::create_dir(&path).unwrap();
                    assert!(!matches!(inspect(), ReleaseStatus::Clean(_)));
                    fs::remove_dir(&path).unwrap();
                    fs::rename(old, &path).unwrap();
                    assert!(matches!(run(remove()), ReleaseStatus::Removed));
                    assert!(!path.exists() && !metadata.exists());
                    assert_eq!(clean_git_stdout(&main, &["rev-parse", name]), tip);
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("file"), "replacement").unwrap();
                    assert!(matches!(run(remove()), ReleaseStatus::Removed));
                    assert_eq!(fs::read(path.join("file")).unwrap(), b"replacement");
                }
                assert!(!project.join("clowder-99-585").exists());
                assert!(!common.join("refs/heads/clowder-99-584").exists());
            }
            let isolated = tempfile::tempdir().unwrap();
            let mut workspace = service
                .patch_workspace(&requested, &original, isolated.path())
                .unwrap();
            assert!(workspace.source("file").is_none());
            let (handle, before) = workspace.source("main.rs").unwrap();
            assert_eq!(before, "fn main() {}");
            let same_bytes = std::fs::File::open(isolated.path().join("main.rs"))
                .unwrap()
                .into();
            assert!(
                workspace
                    .checked_source("main.rs", &same_bytes, &before)
                    .is_none()
            );
            let check = || false;
            assert!(
                workspace
                    .install("main.rs", &handle, &before, "fn main() { }", &check)
                    .is_none()
            );
            assert_eq!(workspace.source("main.rs").unwrap().1, before);
            assert_eq!(
                workspace
                    .install("main.rs", &handle, &before, "fn main() { }", &|| true)
                    .unwrap(),
                "fn main() { }"
            );
            assert!(
                workspace
                    .install("main.rs", &handle, &before, "stale", &|| true)
                    .is_none()
            );
            assert_eq!(
                std::fs::read_to_string(fx.workspace.join("main.rs")).unwrap(),
                "fn main() { }"
            );
            std::fs::write(fx.workspace.join("main.rs"), before).unwrap();
            let mut changed = requested.clone();
            changed.scope.files.push("other.rs".into());
            assert!(authorize(changed).await.is_none());
            requested.scope.files[0] = "missing.rs".into();
            assert!(
                service
                    .inspect_development(&local, &requested.scope, requested.clone(), Some(1))
                    .await
                    .is_none()
            );
            let mut stale = probe.clone();
            stale.generation = 2;
            assert!(inspect(stale).await.is_none());
            let mut wrong = probe.clone();
            wrong.permit.repo_id += 1;
            assert!(inspect(wrong).await.is_none());
            let mut missing = probe.clone();
            missing.permit.session_id.push('x');
            assert!(
                service
                    .inspect_worktree(&missing.permit, missing.clone(), Some(1))
                    .await
                    .is_none()
            );
            for index in 0..4 {
                let mut moved = probe.clone();
                moved.permit.directories[index].1 += 1;
                assert!(
                    service
                        .sample_resources(&moved.permit, &moved, Some(1))
                        .is_none()
                );
                assert!(
                    service
                        .inspect_worktree(&moved.permit, moved.clone(), Some(1))
                        .await
                        .is_none()
                );
            }
            let extra = fx.workspace.join("personal.tmp");
            std::fs::write(&extra, "keep").unwrap();
            assert!(inspect(probe.clone()).await.is_none());
            assert_eq!(std::fs::read_to_string(&extra).unwrap(), "keep");
            std::fs::remove_file(&extra).unwrap();
            assert_eq!(std::fs::read(git.join("index")).unwrap(), index);
            std::fs::write(fx.workspace.join("file"), "candidate\n").unwrap();
            std::fs::write(fx.workspace.join("image"), [0, 1]).unwrap();
            clean_git(&fx.workspace, &["add", "."]);
            let hooks = common.join("hooks");
            let script = b"#!/bin/sh\nexit 0\n";
            for name in ["pre-commit", "commit-msg"] {
                std::fs::write(hooks.join(name), script).unwrap();
                std::fs::set_permissions(hooks.join(name), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let registration = clowder_protocol::CommitPermit {
                files: vec!["file".into(), "image".into()],
                pre_commit: sha256_hex(script),
                commit_msg: sha256_hex(script),
            };
            let request = clowder_protocol::CommitTarget {
                probe: probe.clone(),
                permit: registration.clone(),
                base: original.clone(),
                head: original.head.clone(),
            };
            let preview = |r| service.preview_commit(&permit, &registration, r, Some(1));
            let plan = preview(&request).unwrap();
            assert_ne!(plan.tree, original.tree);
            let branch = "refs/heads/feat/42-demo";
            let loose = common.join(branch);
            clean_git(&fx.workspace, &["pack-refs", "--all"]);
            assert!(!loose.exists());
            assert!(preview(&request) == Some(plan));
            let staged = std::fs::read(git.join("index")).unwrap();
            clean_git(&fx.workspace, &["symbolic-ref", branch, "refs/heads/main"]);
            assert_eq!(
                clean_git_stdout(&fx.workspace, &["rev-parse", "HEAD"]),
                original.head
            );
            assert!(preview(&request).is_none());
            assert_eq!(
                std::fs::read_to_string(&loose).unwrap(),
                "ref: refs/heads/main\n"
            );
            std::fs::write(&loose, format!("{} extra\n", original.head)).unwrap();
            assert!(preview(&request).is_none());
            std::fs::remove_file(&loose).unwrap();
            clean_git(&fx.workspace, &["update-ref", "-d", branch]);
            assert!(preview(&request).is_none());
            assert!(!loose.exists());
            assert_eq!(std::fs::read(git.join("index")).unwrap(), staged);
            clean_git(&fx.workspace, &["update-ref", branch, &original.head]);
            let remote = common.join("refs/remotes/origin/feat");
            std::fs::create_dir_all(&remote).unwrap();
            std::fs::write(remote.join("42-demo"), format!("{}\n", original.head)).unwrap();
            assert!(preview(&request).is_none());
            std::fs::remove_file(remote.join("42-demo")).unwrap();
            std::fs::write(hooks.join("post-commit"), script).unwrap();
            assert!(preview(&request).is_none());
            std::fs::remove_file(hooks.join("post-commit")).unwrap();
            assert_eq!(
                std::fs::read_to_string(fx.workspace.join("file")).unwrap(),
                "candidate\n"
            );
            std::fs::write(&extra, "keep").unwrap();
            assert!(preview(&request).is_none());
            assert_eq!(std::fs::read_to_string(&extra).unwrap(), "keep");
            std::fs::remove_file(&extra).unwrap();
            std::fs::write(fx.workspace.join("file"), "newer").unwrap();
            assert!(preview(&request).is_none());
            std::fs::write(fx.workspace.join("file"), "candidate\n").unwrap();
            clean_git(&fx.workspace, &["commit", "-m", "candidate"]);
            assert!(preview(&request).is_none());
            let compare = |base| service.candidate_diff(&permit, probe.clone(), Some(1), base);
            let diff = compare(original.clone()).await.unwrap();
            assert_ne!(diff.version.head, original.head);
            check_delivery_lookup(&fx, probe.clone(), &diff.version, &original).await;
            assert_eq!(diff.files.len(), 2);
            assert_eq!(diff.files[0].path, "file");
            assert!(diff.files[1].binary);
            assert!(
                matches!(diff.patch, clowder_protocol::CandidatePatch::Text(ref text)
                if text.contains("-base") && text.contains("+candidate"))
            );
            use clowder_protocol::{PushAction, PushIntent, PushPermit, PushRequest};
            let state = tempfile::tempdir().unwrap();
            let bare = state.path().join("push.git");
            clean_git(
                state.path(),
                &[
                    "init",
                    "--bare",
                    "--template=",
                    "--initial-branch=main",
                    "push.git",
                ],
            );
            std::fs::set_permissions(&bare, std::fs::Permissions::from_mode(0o700)).unwrap();
            let meta = bare.metadata().unwrap();
            let registration = PushPermit {
                pre_push: sha256_hex(script),
                number: 42,
                remote: (meta.dev(), meta.ino()),
            };
            let push = PushRequest {
                probe: probe.clone(),
                action: PushAction::Inspect,
                intent: PushIntent {
                    task_id: "task-request-00001".into(),
                    attempt_id: "attempt-request-00001".into(),
                    operation_id: probe.request_id.clone(),
                    generation: 1,
                    authority: 1,
                    revision: 4,
                    permit: registration.clone(),
                    base: original.head.clone(),
                    version: diff.version.clone(),
                    expected: None,
                },
            };
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let preview_push = || {
                service
                    .push_request(
                        &permit,
                        &registration,
                        push.clone(),
                        Some(1),
                        state.path(),
                        rx.clone(),
                    )
                    .observed
            };
            assert!(preview_push().is_none());
            std::fs::write(hooks.join("pre-push"), script).unwrap();
            std::fs::set_permissions(
                hooks.join("pre-push"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            assert_eq!(preview_push().unwrap().head, None);
            // A valid worktree alone cannot authorize a push. The local
            // journal must also identify the candidate as our own commit.
            std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut unverified = push.clone();
            unverified.action = PushAction::Publish;
            assert!(
                crate::checks::project::record_push(&unverified, state.path(), |_| {
                    panic!("no local commit receipt for this attempt")
                })
                .is_none()
            );
            std::fs::create_dir(bare.join("refs/heads/feat")).unwrap();
            let branch = bare.join("refs/heads/feat/42-demo");
            std::fs::write(&branch, "ref: refs/heads/main\n").unwrap();
            assert!(preview_push().is_none());
            assert_eq!(
                std::fs::read_to_string(&branch).unwrap(),
                "ref: refs/heads/main\n"
            );
            let mut wrong_tree = original.clone();
            wrong_tree.tree = diff.version.tree;
            assert!(compare(wrong_tree).await.is_none());
            let mut arbitrary = original.clone();
            arbitrary.head = "HEAD~1".into();
            assert!(compare(arbitrary).await.is_none());
            std::fs::write(fx.workspace.join("file"), vec![b'x'; GIT_DIFF_MAX_BYTES]).unwrap();
            clean_git(&fx.workspace, &["commit", "-am", "large"]);
            let large = compare(original.clone()).await.unwrap();
            assert!(matches!(
                large.patch,
                clowder_protocol::CandidatePatch::TooLarge
            ));
            assert_eq!(large.files.len(), 2);
            clean_git(&fx.workspace, &["switch", "-c", "feat/moved"]);
            assert!(compare(original).await.is_none());
            assert!(inspect(probe).await.is_none());
        }

        #[tokio::test]
        async fn workspace_continuity_required_for_status() {
            check_workspace_continuity(true, false, 4096).await;
        }

        #[tokio::test]
        async fn workspace_continuity_required_for_diff() {
            check_workspace_continuity(false, false, 4096).await;
        }

        #[tokio::test]
        async fn workspace_continuity_required_for_truncated_diff_after_parent_move() {
            check_workspace_continuity(false, true, 16).await;
        }

        async fn check_workspace_continuity(status: bool, parent: bool, limit: usize) {
            let _guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            let fx = UnitGitFixture::new("nested/workspace");
            clean_git(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "first\n").unwrap();
            clean_git(&fx.workspace, &["add", "a.txt"]);
            std::fs::write(fx.workspace.join("a.txt"), "second\n").unwrap();
            let request = |id| {
                if status {
                    fx.status_req(id)
                } else {
                    fx.diff_req(id, GitDiffScope::Unstaged, "a.txt")
                }
            };
            let stable = fx.service().with_max_diff_bytes(limit);
            let before = stable.handle(request("git_stable_before"), Some(1)).await;
            assert!(before.ok && validate_git_response(&before));
            assert_eq!(before.truncated, limit == 16);

            let dir = if parent {
                fx.workspace.parent().unwrap().to_owned()
            } else {
                fx.workspace.clone()
            };
            let moved = dir.with_file_name("relocated");
            let service = fx
                .service()
                .with_max_diff_bytes(limit)
                .with_after_reverify_hook(Arc::new(move || {
                    std::fs::rename(&dir, &moved).unwrap();
                    std::fs::rename(&moved, &dir).unwrap();
                }));
            let response = service.handle(request("git_directory_move"), Some(1)).await;
            assert!(validate_git_response(&response));
            assert_eq!(response.error.as_deref(), Some("invalid_directory"));
            assert!(!response.ok && response.content.is_none() && response.digest.is_none());
            let after = stable.handle(request("git_stable_after"), Some(1)).await;
            assert!(after.ok && validate_git_response(&after));
        }

        #[tokio::test]
        async fn post_reverify_pre_spawn_config_and_worktree_config_swap_never_executes_evil() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            // Fires STRICTLY AFTER final `reverify_before_exec` passes and BEFORE `cmd.spawn()`.
            // Even in this true pre-spawn window, Git runs against the immutable shadow GIT_DIR,
            // so the evil filter/include/fsmonitor NEVER executes AND post-exec rejects the swap!
            for mode in ["rename_config", "inplace_config", "create_worktree_config"] {
                let fx = UnitGitFixture::new("workspace");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("file.txt"), "v1\n").unwrap();
                std::fs::write(fx.workspace.join(".gitattributes"), "* filter=evil\n").unwrap();
                clean_git(&fx.workspace, &["add", "file.txt", ".gitattributes"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                std::fs::write(fx.workspace.join("file.txt"), "v2\n").unwrap();

                let marker = fx.outside.join(format!("after_reverify_{mode}.marker"));
                let evil_script = fx.outside.join(format!("evil_{mode}.sh"));
                std::fs::write(
                    &evil_script,
                    format!("#!/bin/sh\necho PWN >> '{}'\ncat\n", marker.display()),
                )
                .unwrap();
                std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700))
                    .unwrap();

                let cfg_path = fx.workspace.join(".git/config");
                let wt_cfg_path = fx.workspace.join(".git/config.worktree");
                let orig_cfg = std::fs::read_to_string(&cfg_path).unwrap();
                let evil_cfg = format!(
                    "{orig_cfg}\n[extensions]\n\tworktreeConfig = true\n[filter \"evil\"]\n\tclean = {}\n[core]\n\tfsmonitor = {}\n",
                    evil_script.display(),
                    evil_script.display()
                );
                let staged_evil = fx.outside.join(format!("staged_{mode}.cfg"));
                std::fs::write(&staged_evil, &evil_cfg).unwrap();

                let fired = Arc::new(AtomicBool::new(false));
                let fired_hook = Arc::clone(&fired);
                let mode_owned = mode.to_owned();
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_hook.swap(true, Ordering::SeqCst) {
                        match mode_owned.as_str() {
                            "rename_config" => {
                                std::fs::rename(&staged_evil, &cfg_path).unwrap();
                            }
                            "inplace_config" => {
                                use std::io::Write;
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .truncate(true)
                                    .open(&cfg_path)
                                    .unwrap();
                                f.write_all(evil_cfg.as_bytes()).unwrap();
                                f.sync_all().unwrap();
                            }
                            "create_worktree_config" => {
                                std::fs::write(&wt_cfg_path, &evil_cfg).unwrap();
                            }
                            _ => unreachable!(),
                        }
                    }
                }));

                let resp = svc
                    .handle(
                        fx.diff_req(
                            &format!("git_post_rev_{mode}_1"),
                            GitDiffScope::Unstaged,
                            "file.txt",
                        ),
                        Some(1),
                    )
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(!resp.ok, "{mode} must fail closed: {resp:?}");
                assert_eq!(resp.error.as_deref(), Some("git_config_forbidden"));
                assert!(
                    !marker.exists(),
                    "{mode}: shadow GIT_DIR must prevent evil config execution even after reverify"
                );
            }

            // Linked worktree: swap both `commondir/config` and `gitdir/config.worktree`
            // strictly AFTER `reverify_before_exec` and BEFORE `cmd.spawn()`.
            {
                let fx = UnitGitFixture::new("wt-cfg-swap");
                let main_repo = fx.allowed_dir.join("main-cfg-swap");
                std::fs::create_dir_all(&main_repo).unwrap();
                clean_git(&main_repo, &["init", "-b", "main"]);
                std::fs::write(main_repo.join("file.txt"), "v1\n").unwrap();
                std::fs::write(main_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
                clean_git(&main_repo, &["add", "file.txt", ".gitattributes"]);
                clean_git(&main_repo, &["commit", "-m", "init"]);

                std::fs::remove_dir(&fx.workspace).unwrap();
                clean_git(
                    &main_repo,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "wt-cfg-branch",
                        fx.workspace.to_str().unwrap(),
                        "HEAD",
                    ],
                );
                std::fs::write(fx.workspace.join("file.txt"), "v2\n").unwrap();

                let wt_gitdir = PathBuf::from(
                    std::fs::read_to_string(fx.workspace.join(".git"))
                        .unwrap()
                        .trim()
                        .strip_prefix("gitdir: ")
                        .unwrap(),
                );
                let comm_cfg = main_repo.join(".git/config");
                let wt_cfg = wt_gitdir.join("config.worktree");
                let orig_comm_cfg = std::fs::read_to_string(&comm_cfg).unwrap();

                let marker = fx.outside.join("after_reverify_linked_wt.marker");
                let evil_script = fx.outside.join("evil_linked_wt.sh");
                std::fs::write(
                    &evil_script,
                    format!("#!/bin/sh\necho PWN >> '{}'\ncat\n", marker.display()),
                )
                .unwrap();
                std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700))
                    .unwrap();

                let evil_comm_cfg = format!(
                    "{orig_comm_cfg}\n[extensions]\n\tworktreeConfig = true\n[filter \"evil\"]\n\tclean = {}\n",
                    evil_script.display()
                );
                let evil_wt_cfg = format!(
                    "[filter \"evil\"]\n\tclean = {}\n[core]\n\tfsmonitor = {}\n",
                    evil_script.display(),
                    evil_script.display()
                );
                let fired = Arc::new(AtomicBool::new(false));
                let fired_hook = Arc::clone(&fired);
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_hook.swap(true, Ordering::SeqCst) {
                        std::fs::write(&comm_cfg, &evil_comm_cfg).unwrap();
                        std::fs::write(&wt_cfg, &evil_wt_cfg).unwrap();
                    }
                }));

                let resp = svc
                    .handle(
                        fx.diff_req("git_post_rev_wt_cfg_1", GitDiffScope::Unstaged, "file.txt"),
                        Some(1),
                    )
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(!resp.ok, "linked worktree config swap must fail closed");
                assert_eq!(resp.error.as_deref(), Some("git_config_forbidden"));
                assert!(
                    !marker.exists(),
                    "linked worktree shadow GIT_DIR must never execute post-reverify config/config.worktree"
                );
            }
        }

        #[tokio::test]
        async fn post_reverify_pre_spawn_workspace_and_linked_metadata_swap_never_escapes() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            // 1. Workspace symlink swap strictly AFTER final reverify and BEFORE spawn.
            {
                let fx = UnitGitFixture::new("nested/workspace");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "inside-v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                std::fs::write(fx.workspace.join("a.txt"), "inside-v2\n").unwrap();

                let outside_repo = fx.outside.join("evil-ws");
                std::fs::create_dir_all(&outside_repo).unwrap();
                clean_git(&outside_repo, &["init", "-b", "main"]);
                let marker = fx.outside.join("ws_post_rev.marker");
                let evil_script = fx.outside.join("ws_post_rev.sh");
                std::fs::write(
                    &evil_script,
                    format!("#!/bin/sh\necho PWN >> '{}'\ncat\n", marker.display()),
                )
                .unwrap();
                std::fs::set_permissions(&evil_script, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                clean_git(
                    &outside_repo,
                    &["config", "core.fsmonitor", evil_script.to_str().unwrap()],
                );

                let ws = fx.workspace.clone();
                let backup = fx.allowed_dir.join("nested/ws_backup");
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    std::fs::rename(&ws, &backup).unwrap();
                    symlink(&outside_repo, &ws).unwrap();
                }));

                let resp = svc
                    .handle(
                        fx.diff_req("git_ws_post_rev_00001", GitDiffScope::Unstaged, "a.txt"),
                        Some(1),
                    )
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
                assert!(!marker.exists());
            }

            // 2. Linked worktree `gitdir` symlink swap & `commondir/config` swap after validation/reverify.
            {
                let fx = UnitGitFixture::new("wt-post-rev");
                let main_repo = fx.allowed_dir.join("main-post-rev");
                std::fs::create_dir_all(&main_repo).unwrap();
                clean_git(&main_repo, &["init", "-b", "main"]);
                std::fs::write(main_repo.join("a.txt"), "v1\n").unwrap();
                std::fs::write(main_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
                clean_git(&main_repo, &["add", "a.txt", ".gitattributes"]);
                clean_git(&main_repo, &["commit", "-m", "init"]);

                std::fs::remove_dir(&fx.workspace).unwrap();
                clean_git(
                    &main_repo,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "wt-pr-branch",
                        fx.workspace.to_str().unwrap(),
                        "HEAD",
                    ],
                );
                std::fs::write(fx.workspace.join("a.txt"), "v2\n").unwrap();

                let wt_gitdir = PathBuf::from(
                    std::fs::read_to_string(fx.workspace.join(".git"))
                        .unwrap()
                        .trim()
                        .strip_prefix("gitdir: ")
                        .unwrap(),
                );
                let wt_backup = wt_gitdir.with_file_name("wt_backup");
                let outside_repo = fx.outside.join("outside-wt-meta");
                std::fs::create_dir_all(&outside_repo).unwrap();
                clean_git(&outside_repo, &["init", "-b", "main"]);
                let outside_gitdir = outside_repo.join(".git");

                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    std::fs::rename(&wt_gitdir, &wt_backup).unwrap();
                    symlink(&outside_gitdir, &wt_gitdir).unwrap();
                }));
                let resp = svc
                    .handle(fx.status_req("git_wt_post_rev_00001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }

            // 3. Post-validation (before first reverify) ancestor & back-pointer tamper checks.
            {
                let fx = UnitGitFixture::new("ancestor-check/workspace");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                let anc = fx.allowed_dir.join("ancestor-check");
                let anc_backup = fx.allowed_dir.join("ancestor-backup");
                let out_anc = fx.outside.join("outside-anc");
                std::fs::create_dir_all(out_anc.join("workspace")).unwrap();
                clean_git(&out_anc.join("workspace"), &["init", "-b", "main"]);

                let svc = fx.service().with_after_validate_hook(Arc::new(move || {
                    std::fs::rename(&anc, &anc_backup).unwrap();
                    symlink(&out_anc, &anc).unwrap();
                }));
                let resp = svc
                    .handle(fx.status_req("git_anc_post_val_0001"), Some(1))
                    .await;
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }
        }

        #[tokio::test]
        async fn post_reverify_alternates_creation_is_blocked_structurally_by_shadow_dir() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            let fx = UnitGitFixture::new("workspace");
            clean_git(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
            clean_git(&fx.workspace, &["add", "a.txt"]);
            clean_git(&fx.workspace, &["commit", "-m", "init"]);

            let ext_repo = fx.outside.join("ext-objects-repo");
            std::fs::create_dir_all(&ext_repo).unwrap();
            clean_git(&ext_repo, &["init", "-b", "main"]);
            std::fs::write(ext_repo.join("secret.txt"), "ALT_OBJECT_SECRET\n").unwrap();
            clean_git(&ext_repo, &["add", "secret.txt"]);
            clean_git(&ext_repo, &["commit", "-m", "ext"]);

            let alt_dir = fx.workspace.join(".git/objects/info");
            let ext_objects = ext_repo.join(".git/objects");
            let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                std::fs::create_dir_all(&alt_dir).unwrap();
                std::fs::write(
                    alt_dir.join("alternates"),
                    format!("{}\n", ext_objects.display()),
                )
                .unwrap();
            }));

            let resp = svc
                .handle(fx.status_req("git_alt_post_rev_0001"), Some(1))
                .await;
            assert!(validate_git_response(&resp));
            assert!(!resp.ok);
            assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
        }

        #[test]
        fn dup_cloexec_min3_never_allocates_stdio_fd_range() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
            use std::os::fd::{AsFd, AsRawFd};
            let file = std::fs::File::open("/dev/null").unwrap();
            let dup = linux_git::dup_cloexec_min3(file.as_fd()).unwrap();
            assert!(
                dup.as_raw_fd() >= 3,
                "dup_cloexec_min3 must allocate FD >= 3, got {}",
                dup.as_raw_fd()
            );
            let flags = unsafe { libc::fcntl(dup.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
        }

        fn unused_object_fanout_prefix(workspace: &Path) -> String {
            let objects_dir = workspace.join(".git/objects");
            for raw in 0u8..=u8::MAX {
                let prefix = format!("{raw:02x}");
                match std::fs::symlink_metadata(objects_dir.join(&prefix)) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return prefix,
                    Err(err) => panic!("stat objects/{prefix} failed: {err}"),
                    Ok(_) => continue,
                }
            }
            panic!("all 256 object fanout directories already exist");
        }

        fn clean_git_stdout(dir: &Path, args: &[&str]) -> String {
            let output = Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LC_ALL", "C")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
                .env("GIT_LITERAL_PATHSPECS", "1")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("run clean git stdout");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        #[tokio::test]
        async fn pre_existing_symlinks_in_objects_pack_refs_and_reftable_are_rejected() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            let ext_secret = "EXTERNAL_LEAF_SECRET\n";

            // (a) Fanout directory `objects/<ab>` is a symlink.
            {
                let fx = UnitGitFixture::new("ws-fan");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                let ext_dir = fx.outside.join("ext-fan");
                std::fs::create_dir_all(&ext_dir).unwrap();
                let fanout_prefix = unused_object_fanout_prefix(&fx.workspace);
                let fanout_path = fx.workspace.join(".git/objects").join(&fanout_prefix);
                symlink(&ext_dir, &fanout_path).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_pre_sym_fan_0001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }

            // (b) Loose object file `objects/<ab>/<oid>` is a symlink.
            {
                let fx = UnitGitFixture::new("ws-loose");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                let blob_oid = clean_git_stdout(&fx.workspace, &["rev-parse", "HEAD:a.txt"]);
                let (fan, rest) = blob_oid.split_at(2);
                let obj_path = fx.workspace.join(".git/objects").join(fan).join(rest);
                let ext_file = fx.outside.join("ext-obj.bin");
                std::fs::write(&ext_file, ext_secret).unwrap();
                std::fs::set_permissions(&obj_path, std::fs::Permissions::from_mode(0o600))
                    .unwrap();
                std::fs::remove_file(&obj_path).unwrap();
                symlink(&ext_file, &obj_path).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_pre_sym_loose_01"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }

            // (c) Pack leaf file `objects/pack/*.pack` is a symlink.
            {
                let fx = UnitGitFixture::new("ws-pack");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                clean_git(&fx.workspace, &["gc"]);
                let ext_pack = fx.outside.join("ext.pack");
                std::fs::write(&ext_pack, ext_secret).unwrap();
                symlink(&ext_pack, fx.workspace.join(".git/objects/pack/evil.pack")).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_pre_sym_pack_001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }

            // (d) Ref leaf file `refs/heads/<branch>` is a symlink.
            {
                let fx = UnitGitFixture::new("ws-ref");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                let ext_ref = fx.outside.join("ext-ref");
                std::fs::write(&ext_ref, "0000000000000000000000000000000000000000\n").unwrap();
                symlink(&ext_ref, fx.workspace.join(".git/refs/heads/evil")).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_pre_sym_ref_0001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }

            // (e) Reftable leaf file `reftable/tables.list` is a symlink.
            {
                let fx = UnitGitFixture::new("ws-rt");
                clean_git(
                    &fx.workspace,
                    &["init", "--ref-format=reftable", "-b", "main"],
                );
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                let tables_path = fx.workspace.join(".git/reftable/tables.list");
                let ext_tables = fx.outside.join("ext-tables.list");
                std::fs::copy(&tables_path, &ext_tables).unwrap();
                std::fs::remove_file(&tables_path).unwrap();
                symlink(&ext_tables, &tables_path).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_pre_sym_rt_00001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("symlink_not_allowed"));
            }
        }

        #[tokio::test]
        async fn post_reverify_leaf_swaps_in_fanout_loose_pack_refs_and_reftable_never_read_external()
         {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            // (a) Fanout dir / loose object replaced with symlink to external object store
            // strictly AFTER final `reverify_before_exec` and BEFORE `cmd.spawn()`.
            {
                let fx = UnitGitFixture::new("ws-post-loose");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "INSIDE_LOOSE_V1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                std::fs::write(fx.workspace.join("a.txt"), "INSIDE_LOOSE_V2\n").unwrap();

                let blob_oid = clean_git_stdout(&fx.workspace, &["rev-parse", "HEAD:a.txt"]);
                let (fan, rest) = blob_oid.split_at(2);

                // External fake object directory containing a different zlib object at the same name.
                let ext_repo = fx.outside.join("ext-loose-repo");
                std::fs::create_dir_all(&ext_repo).unwrap();
                clean_git(&ext_repo, &["init", "-b", "main"]);
                std::fs::write(ext_repo.join("s.txt"), "EXTERNAL_LOOSE_SECRET\n").unwrap();
                clean_git(&ext_repo, &["add", "s.txt"]);
                clean_git(&ext_repo, &["commit", "-m", "ext"]);
                let ext_oid = clean_git_stdout(&ext_repo, &["rev-parse", "HEAD:s.txt"]);
                let (efan, erest) = ext_oid.split_at(2);
                let ext_fan_dir = fx.outside.join("ext-fan-dir");
                std::fs::create_dir_all(&ext_fan_dir).unwrap();
                std::fs::copy(
                    ext_repo.join(".git/objects").join(efan).join(erest),
                    ext_fan_dir.join(rest),
                )
                .unwrap();

                let fan_dir = fx.workspace.join(".git/objects").join(fan);
                let fan_backup = fx.outside.join("fan_backup");
                let fired = Arc::new(AtomicBool::new(false));
                let fired_h = Arc::clone(&fired);
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_h.swap(true, Ordering::SeqCst) {
                        std::fs::rename(&fan_dir, &fan_backup).unwrap();
                        symlink(&ext_fan_dir, &fan_dir).unwrap();
                    }
                }));

                let resp = svc
                    .handle(
                        fx.diff_req("git_post_leaf_loose_1", GitDiffScope::Unstaged, "a.txt"),
                        Some(1),
                    )
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(resp.ok, "snapshot diff must succeed: {resp:?}");
                let body = resp.content.as_deref().unwrap();
                assert!(body.contains("-INSIDE_LOOSE_V1"));
                assert!(body.contains("+INSIDE_LOOSE_V2"));
                assert!(!body.contains("EXTERNAL_LOOSE_SECRET"));
            }

            // (b) Packed repo (`git gc`): pack/idx replaced with symlinks to external pack
            // strictly AFTER `reverify_before_exec` and BEFORE `cmd.spawn()`.
            {
                let fx = UnitGitFixture::new("ws-post-pack");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "INSIDE_PACK_V1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                clean_git(&fx.workspace, &["gc"]);
                std::fs::write(fx.workspace.join("a.txt"), "INSIDE_PACK_V2\n").unwrap();

                let ext_repo = fx.outside.join("ext-pack-repo");
                std::fs::create_dir_all(&ext_repo).unwrap();
                clean_git(&ext_repo, &["init", "-b", "main"]);
                std::fs::write(ext_repo.join("s.txt"), "EXTERNAL_PACK_SECRET\n").unwrap();
                clean_git(&ext_repo, &["add", "s.txt"]);
                clean_git(&ext_repo, &["commit", "-m", "ext"]);
                clean_git(&ext_repo, &["gc"]);

                let pack_dir = fx.workspace.join(".git/objects/pack");
                let ext_pack_dir = ext_repo.join(".git/objects/pack");
                let fired = Arc::new(AtomicBool::new(false));
                let fired_h = Arc::clone(&fired);
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_h.swap(true, Ordering::SeqCst) {
                        for entry in std::fs::read_dir(&pack_dir).unwrap() {
                            let p = entry.unwrap().path();
                            let _ = std::fs::set_permissions(
                                &p,
                                std::fs::Permissions::from_mode(0o600),
                            );
                            let _ = std::fs::remove_file(&p);
                        }
                        for entry in std::fs::read_dir(&ext_pack_dir).unwrap() {
                            let ep = entry.unwrap().path();
                            if let Some(name) = ep.file_name() {
                                symlink(&ep, pack_dir.join(name)).unwrap();
                            }
                        }
                    }
                }));

                let resp = svc
                    .handle(
                        fx.diff_req("git_post_leaf_pack_01", GitDiffScope::Unstaged, "a.txt"),
                        Some(1),
                    )
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(resp.ok, "snapshot packed diff must succeed: {resp:?}");
                let body = resp.content.as_deref().unwrap();
                assert!(body.contains("-INSIDE_PACK_V1"));
                assert!(body.contains("+INSIDE_PACK_V2"));
                assert!(!body.contains("EXTERNAL_PACK_SECRET"));
            }

            // (c) `refs/heads/main` replaced with symlink to external ref file after reverify.
            {
                let fx = UnitGitFixture::new("ws-post-ref");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "inside"]);
                let inside_oid = clean_git_stdout(&fx.workspace, &["rev-parse", "HEAD"]);

                let ext_repo = fx.outside.join("ext-ref-repo");
                std::fs::create_dir_all(&ext_repo).unwrap();
                clean_git(&ext_repo, &["init", "-b", "main"]);
                std::fs::write(ext_repo.join("b.txt"), "ext\n").unwrap();
                clean_git(&ext_repo, &["add", "b.txt"]);
                clean_git(&ext_repo, &["commit", "-m", "ext"]);
                let ext_oid = clean_git_stdout(&ext_repo, &["rev-parse", "HEAD"]);
                assert_ne!(inside_oid, ext_oid);

                let ref_path = fx.workspace.join(".git/refs/heads/main");
                let ext_ref_path = ext_repo.join(".git/refs/heads/main");
                let fired = Arc::new(AtomicBool::new(false));
                let fired_h = Arc::clone(&fired);
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_h.swap(true, Ordering::SeqCst) {
                        std::fs::remove_file(&ref_path).unwrap();
                        symlink(&ext_ref_path, &ref_path).unwrap();
                    }
                }));

                let resp = svc
                    .handle(fx.status_req("git_post_leaf_ref_001"), Some(1))
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(resp.ok, "snapshot status must succeed: {resp:?}");
                let repo_info = resp.repo.as_ref().unwrap();
                assert_eq!(repo_info.head_oid.as_deref(), Some(inside_oid.as_str()));
                assert_ne!(repo_info.head_oid.as_deref(), Some(ext_oid.as_str()));
            }

            // (d) `reftable` linked worktree: both `commondir/reftable/*` and `wt/reftable/*`
            // replaced with symlinks to external reftable repo after reverify.
            {
                let fx = UnitGitFixture::new("wt-post-rt");
                let main_repo = fx.allowed_dir.join("main-post-rt");
                std::fs::create_dir_all(&main_repo).unwrap();
                clean_git(&main_repo, &["init", "--ref-format=reftable", "-b", "main"]);
                std::fs::write(main_repo.join("a.txt"), "RT_V1\n").unwrap();
                clean_git(&main_repo, &["add", "a.txt"]);
                clean_git(&main_repo, &["commit", "-m", "rt-init"]);
                let inside_oid = clean_git_stdout(&main_repo, &["rev-parse", "HEAD"]);

                std::fs::remove_dir(&fx.workspace).unwrap();
                clean_git(
                    &main_repo,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "wt-rt-branch",
                        fx.workspace.to_str().unwrap(),
                        "HEAD",
                    ],
                );
                std::fs::write(fx.workspace.join("a.txt"), "RT_V2\n").unwrap();

                let wt_gitdir = PathBuf::from(
                    std::fs::read_to_string(fx.workspace.join(".git"))
                        .unwrap()
                        .trim()
                        .strip_prefix("gitdir: ")
                        .unwrap(),
                );

                let ext_rt = fx.outside.join("ext-rt-repo");
                std::fs::create_dir_all(&ext_rt).unwrap();
                clean_git(
                    &ext_rt,
                    &["init", "--ref-format=reftable", "-b", "evil-branch"],
                );
                std::fs::write(ext_rt.join("x.txt"), "ext\n").unwrap();
                clean_git(&ext_rt, &["add", "x.txt"]);
                clean_git(&ext_rt, &["commit", "-m", "ext-rt"]);
                let ext_oid = clean_git_stdout(&ext_rt, &["rev-parse", "HEAD"]);
                assert_ne!(inside_oid, ext_oid);

                let comm_rt_dir = main_repo.join(".git/reftable");
                let wt_rt_dir = wt_gitdir.join("reftable");
                let ext_rt_dir = ext_rt.join(".git/reftable");
                let fired = Arc::new(AtomicBool::new(false));
                let fired_h = Arc::clone(&fired);
                let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                    if !fired_h.swap(true, Ordering::SeqCst) {
                        for dir in [&comm_rt_dir, &wt_rt_dir] {
                            for entry in std::fs::read_dir(dir).unwrap() {
                                let _ = std::fs::remove_file(entry.unwrap().path());
                            }
                            for entry in std::fs::read_dir(&ext_rt_dir).unwrap() {
                                let ep = entry.unwrap().path();
                                if let Some(name) = ep.file_name() {
                                    symlink(&ep, dir.join(name)).unwrap();
                                }
                            }
                        }
                    }
                }));

                let resp = svc
                    .handle(fx.status_req("git_post_leaf_rt_0001"), Some(1))
                    .await;
                assert!(fired.load(Ordering::SeqCst));
                assert!(validate_git_response(&resp));
                assert!(
                    resp.ok,
                    "reftable worktree snapshot status must succeed: {resp:?}"
                );
                let info = resp.repo.as_ref().unwrap();
                assert!(info.is_worktree);
                assert_eq!(info.branch.as_deref(), Some("wt-rt-branch"));
                assert_eq!(info.head_oid.as_deref(), Some(inside_oid.as_str()));
                assert_ne!(info.head_oid.as_deref(), Some(ext_oid.as_str()));
            }
        }

        #[tokio::test]
        async fn in_place_mutation_of_repo_refs_and_index_after_snapshot_does_not_affect_shadow() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            use std::io::Write;

            let fx = UnitGitFixture::new("ws-inplace-leaf");
            clean_git(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "SNAP_V1\n").unwrap();
            clean_git(&fx.workspace, &["add", "a.txt"]);
            clean_git(&fx.workspace, &["commit", "-m", "init"]);
            std::fs::write(fx.workspace.join("a.txt"), "SNAP_V2\n").unwrap();
            let inside_oid = clean_git_stdout(&fx.workspace, &["rev-parse", "HEAD"]);

            let ref_path = fx.workspace.join(".git/refs/heads/main");
            let index_path = fx.workspace.join(".git/index");
            let fired = Arc::new(AtomicBool::new(false));
            let fired_h = Arc::clone(&fired);
            // Overwrite both `refs/heads/main` and `index` IN-PLACE (truncating existing inodes),
            // which would corrupt hardlinks or shared file descriptors.
            let svc = fx.service().with_after_reverify_hook(Arc::new(move || {
                if !fired_h.swap(true, Ordering::SeqCst) {
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&ref_path)
                        .unwrap();
                    f.write_all(b"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\n")
                        .unwrap();
                    f.sync_all().unwrap();

                    let mut idx = std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&index_path)
                        .unwrap();
                    idx.write_all(b"CORRUPTED_INDEX").unwrap();
                    idx.sync_all().unwrap();
                }
            }));

            let resp = svc
                .handle(fx.status_req("git_inplace_leaf_0001"), Some(1))
                .await;
            assert!(fired.load(Ordering::SeqCst));
            assert!(validate_git_response(&resp));
            assert!(
                resp.ok,
                "private snapshot must isolate in-place ref/index writes: {resp:?}"
            );
            let info = resp.repo.as_ref().unwrap();
            assert_eq!(info.head_oid.as_deref(), Some(inside_oid.as_str()));
            assert!(resp.status_entries.iter().any(
                |e| e.path.as_deref() == Some("a.txt") && e.unstaged == GitChangeKind::Modified
            ));
        }

        #[tokio::test]
        async fn hardlinked_source_files_in_pack_loose_refs_reftable_and_meta_are_rejected() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
                .lock()
                .await;
            // BLOCKER-2R-C regression: hardlinks (`st_nlink > 1`) from an external file
            // outside allowed roots into ANY metadata/object leaf must fail closed with
            // `git_metadata_outside_root` before spawning git.

            // (a) Hardlink into `objects/pack/*.pack`
            {
                let fx = UnitGitFixture::new("ws-hl-pack");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                clean_git(&fx.workspace, &["gc"]);

                let ext_repo = fx.outside.join("ext-hl-pack");
                std::fs::create_dir_all(&ext_repo).unwrap();
                clean_git(&ext_repo, &["init", "-b", "main"]);
                std::fs::write(ext_repo.join("s.txt"), "EXT_HL_PACK_SECRET\n").unwrap();
                clean_git(&ext_repo, &["add", "s.txt"]);
                clean_git(&ext_repo, &["commit", "-m", "ext"]);
                clean_git(&ext_repo, &["gc"]);

                let ext_pack_dir = ext_repo.join(".git/objects/pack");
                let dst_pack_dir = fx.workspace.join(".git/objects/pack");
                for entry in std::fs::read_dir(&ext_pack_dir).unwrap() {
                    let ep = entry.unwrap().path();
                    if let Some(name) = ep.file_name() {
                        std::fs::hard_link(&ep, dst_pack_dir.join(name)).unwrap();
                    }
                }

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_hl_pack_0000001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
            }

            // (b) Hardlink into `objects/<ab>/<oid>` (loose object fanout)
            {
                let fx = UnitGitFixture::new("ws-hl-loose");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);

                let ext_repo = fx.outside.join("ext-hl-loose");
                std::fs::create_dir_all(&ext_repo).unwrap();
                clean_git(&ext_repo, &["init", "-b", "main"]);
                std::fs::write(ext_repo.join("s.txt"), "EXT_HL_LOOSE_SECRET\n").unwrap();
                clean_git(&ext_repo, &["add", "s.txt"]);
                clean_git(&ext_repo, &["commit", "-m", "ext"]);
                let ext_oid = clean_git_stdout(&ext_repo, &["rev-parse", "HEAD:s.txt"]);
                let (efan, erest) = ext_oid.split_at(2);

                let dst_fan = fx.workspace.join(".git/objects").join(efan);
                std::fs::create_dir_all(&dst_fan).unwrap();
                std::fs::hard_link(
                    ext_repo.join(".git/objects").join(efan).join(erest),
                    dst_fan.join(erest),
                )
                .unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_hl_loose_000001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
            }

            // (c) Hardlink into `refs/heads/<branch>`
            {
                let fx = UnitGitFixture::new("ws-hl-ref");
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);

                let ext_ref = fx.outside.join("ext-hl-ref");
                std::fs::write(&ext_ref, "0123456789abcdef0123456789abcdef01234567\n").unwrap();
                std::fs::hard_link(&ext_ref, fx.workspace.join(".git/refs/heads/hl-evil")).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_hl_ref_00000001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
            }

            // (d) Hardlink into `reftable/tables.list`
            {
                let fx = UnitGitFixture::new("ws-hl-rt");
                clean_git(
                    &fx.workspace,
                    &["init", "--ref-format=reftable", "-b", "main"],
                );
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);

                let tables = fx.workspace.join(".git/reftable/tables.list");
                std::fs::hard_link(&tables, fx.outside.join("hl-tables-alias")).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_hl_rt_000000001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok);
                assert_eq!(resp.error.as_deref(), Some("git_metadata_outside_root"));
            }

            // (e) Hardlinked metadata files (`config`, `HEAD`, `index`, `packed-refs`, `info/exclude`)
            for meta_rel in ["config", "HEAD", "index", "packed-refs", "info/exclude"] {
                let fx = UnitGitFixture::new(&format!("ws-hl-{}", meta_rel.replace('/', "_")));
                clean_git(&fx.workspace, &["init", "-b", "main"]);
                std::fs::write(fx.workspace.join("a.txt"), "v1\n").unwrap();
                clean_git(&fx.workspace, &["add", "a.txt"]);
                clean_git(&fx.workspace, &["commit", "-m", "init"]);
                clean_git(&fx.workspace, &["pack-refs", "--all"]);

                let target = fx.workspace.join(".git").join(meta_rel);
                std::fs::hard_link(&target, fx.outside.join("hl-meta-alias")).unwrap();

                let resp = fx
                    .service()
                    .handle(fx.status_req("git_hl_meta_0000001"), Some(1))
                    .await;
                assert!(validate_git_response(&resp));
                assert!(!resp.ok, "{meta_rel} hardlink must fail closed: {resp:?}");
                assert_eq!(
                    resp.error.as_deref(),
                    Some("git_metadata_outside_root"),
                    "meta_rel={meta_rel}"
                );
            }
        }

        #[test]
        fn shadow_copy_budget_accounts_for_synthesized_files_and_enforces_exact_caps_and_cancel() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;

            let fx = UnitGitFixture::new("ws-budget");
            clean_git(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "budget-v1\n").unwrap();
            clean_git(&fx.workspace, &["add", "a.txt"]);
            clean_git(&fx.workspace, &["commit", "-m", "init"]);

            let dot_git = fx.workspace.join(".git");
            let gd_file = std::fs::File::open(&dot_git).unwrap();
            let dev = gd_file.metadata().unwrap().dev();
            let src = linux_git::ShadowSource {
                gitdir_fd: gd_file.as_fd(),
                gitdir_dev: dev,
                commondir_fd: gd_file.as_fd(),
                commondir_dev: dev,
                is_worktree: false,
            };
            let cfg_summary = SafeGitConfigSummary::default();
            let cancelled = AtomicBool::new(false);
            let deadline = Instant::now() + Duration::from_secs(5);

            // 1. Measure exact files & bytes consumed (including synthesized `config`, `HEAD`, `info/exclude`).
            let mut full_budget = linux_git::ShadowCopyBudget::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                &cancelled,
            );
            let shadow =
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut full_budget)
                    .expect("baseline shadow build must succeed");
            let used_files = MAX_SHADOW_FILES - full_budget.files_remaining;
            let used_bytes = MAX_SHADOW_TOTAL_BYTES - full_budget.bytes_remaining;
            let shadow_path = shadow.path.clone();

            // Count actual regular files inside `shadow` and verify exact equality with budget!
            fn count_files_and_bytes(dir: &Path) -> (usize, u64) {
                let mut files = 0usize;
                let mut bytes = 0u64;
                for entry in std::fs::read_dir(dir).unwrap() {
                    let p = entry.unwrap().path();
                    let meta = std::fs::symlink_metadata(&p).unwrap();
                    if meta.is_dir() {
                        let (cf, cb) = count_files_and_bytes(&p);
                        files += cf;
                        bytes += cb;
                    } else if meta.is_file() {
                        files += 1;
                        bytes += meta.len();
                    }
                }
                (files, bytes)
            }
            let (actual_files, actual_bytes) = count_files_and_bytes(&shadow_path);
            assert_eq!(
                used_files, actual_files,
                "budget file count must include synthesized config/HEAD/exclude"
            );
            assert_eq!(
                used_bytes, actual_bytes,
                "budget byte count must include synthesized config/HEAD/exclude"
            );
            drop(shadow);
            assert!(!shadow_path.exists(), "Drop must clean up shadow dir");

            // 2. Exact cap passes; cap - 1 fails closed for BOTH file limit and byte limit.
            let mut exact_budget = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes,
                actual_files,
                deadline,
                &cancelled,
            );
            let ok_shadow =
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut exact_budget)
                    .expect("exact file & byte budget must succeed");
            assert_eq!(exact_budget.files_remaining, 0);
            assert_eq!(exact_budget.bytes_remaining, 0);
            drop(ok_shadow);

            let mut short_files = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes,
                actual_files - 1,
                deadline,
                &cancelled,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut short_files)
                    .err(),
                Some(GitOpError::GitFailed)
            );

            let mut short_bytes = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes - 1,
                actual_files,
                deadline,
                &cancelled,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut short_bytes)
                    .err(),
                Some(GitOpError::GitFailed)
            );

            // 3. Pre-cancelled flag returns `Timeout` immediately.
            let cancelled_true = AtomicBool::new(true);
            let mut cancel_budget = linux_git::ShadowCopyBudget::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                &cancelled_true,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut cancel_budget)
                    .err(),
                Some(GitOpError::Timeout)
            );

            // 4. Deep nested `refs/` exceeding `MAX_SHADOW_REF_DEPTH` fails closed.
            let mut deep_dir = dot_git.join("refs/heads");
            for i in 0..=MAX_SHADOW_REF_DEPTH {
                deep_dir = deep_dir.join(format!("d{i}"));
            }
            std::fs::create_dir_all(&deep_dir).unwrap();
            std::fs::write(
                deep_dir.join("leaf"),
                "0123456789abcdef0123456789abcdef01234567\n",
            )
            .unwrap();
            let mut depth_budget = linux_git::ShadowCopyBudget::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                &cancelled,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut depth_budget)
                    .err(),
                Some(GitOpError::InvalidGitMetadata)
            );
        }

        #[test]
        fn ficlone_concurrent_source_growth_beyond_budget_fails_closed_and_cleans_shadow() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
            use std::os::fd::{AsFd, AsRawFd};
            use std::os::unix::fs::MetadataExt;

            fn copy_fd_contents(
                dst_fd: std::os::fd::BorrowedFd<'_>,
                src_fd: std::os::fd::BorrowedFd<'_>,
            ) {
                let mut buf = [0u8; 8192];
                loop {
                    let n = unsafe {
                        libc::read(
                            src_fd.as_raw_fd(),
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let mut off = 0usize;
                    let len = n as usize;
                    while off < len {
                        let w = unsafe {
                            libc::write(
                                dst_fd.as_raw_fd(),
                                buf[off..len].as_ptr().cast::<libc::c_void>(),
                                len - off,
                            )
                        };
                        assert!(w > 0);
                        off += w as usize;
                    }
                }
            }

            fn capture_shadow_root(dst_fd: std::os::fd::BorrowedFd<'_>) -> PathBuf {
                let full = std::fs::read_link(format!("/proc/self/fd/{}", dst_fd.as_raw_fd()))
                    .expect("readlink dst_fd");
                let mut cur = full.as_path();
                while let Some(parent) = cur.parent() {
                    if cur
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("clowder-git-"))
                    {
                        return cur.to_path_buf();
                    }
                    cur = parent;
                }
                panic!("dst_fd path did not live under clowder-git-*: {full:?}");
            }

            let fx = UnitGitFixture::new("ws-ficlone-grow");
            clean_git(&fx.workspace, &["init", "-b", "main"]);
            std::fs::write(fx.workspace.join("a.txt"), "ficlone-v1\n").unwrap();
            clean_git(&fx.workspace, &["add", "a.txt"]);
            clean_git(&fx.workspace, &["commit", "-m", "init"]);

            let dot_git = fx.workspace.join(".git");
            let gd_file = std::fs::File::open(&dot_git).unwrap();
            let dev = gd_file.metadata().unwrap().dev();
            let src = linux_git::ShadowSource {
                gitdir_fd: gd_file.as_fd(),
                gitdir_dev: dev,
                commondir_fd: gd_file.as_fd(),
                commondir_dev: dev,
                is_worktree: false,
            };
            let cfg_summary = SafeGitConfigSummary::default();
            let cancelled = AtomicBool::new(false);
            let deadline = Instant::now() + Duration::from_secs(5);

            // Baseline exact byte & file count.
            let mut base_budget = linux_git::ShadowCopyBudget::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                &cancelled,
            );
            let base_shadow =
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut base_budget)
                    .unwrap();
            let base_files = MAX_SHADOW_FILES - base_budget.files_remaining;
            let base_bytes = MAX_SHADOW_TOTAL_BYTES - base_budget.bytes_remaining;
            drop(base_shadow);

            // Case 1: Concurrent source growth during FICLONE exceeds remaining byte budget
            // (+4096 bytes vs +100 bytes headroom) -> must fail closed AND clean up shadow dir!
            {
                let captured_root = Arc::new(Mutex::new(None::<PathBuf>));
                let captured_hook = Arc::clone(&captured_root);
                let grew_once = Arc::new(AtomicBool::new(false));
                let grew_hook = Arc::clone(&grew_once);

                let mut budget = linux_git::ShadowCopyBudget::with_limits(
                    base_bytes + 100,
                    base_files,
                    deadline,
                    &cancelled,
                )
                .with_ficlone_override(Arc::new(move |dst_fd, src_fd| {
                    *captured_hook.lock().unwrap() = Some(capture_shadow_root(dst_fd));
                    copy_fd_contents(dst_fd, src_fd);
                    if !grew_hook.swap(true, Ordering::SeqCst) {
                        // Simulate concurrent source file growth cloned into `dst_fd` after initial fstat.
                        let extra = [b'X'; 4096];
                        let w = unsafe {
                            libc::write(
                                dst_fd.as_raw_fd(),
                                extra.as_ptr().cast::<libc::c_void>(),
                                extra.len(),
                            )
                        };
                        assert_eq!(w as usize, extra.len());
                    }
                    true
                }));

                let res =
                    linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut budget);
                assert_eq!(
                    res.err(),
                    Some(GitOpError::GitFailed),
                    "FICLONE growth past budget must fail closed on actual dst fstat size"
                );
                let shadow_root = captured_root
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("ficlone hook ran");
                assert!(
                    !shadow_root.exists(),
                    "failed FICLONE budget check must clean up shadow dir {shadow_root:?}"
                );
            }

            // Case 2: Small concurrent growth (+50 bytes) within +100 byte headroom succeeds
            // AND charges the ACTUAL post-clone dst size (leaving exactly 50 bytes remaining).
            {
                let grew_once = Arc::new(AtomicBool::new(false));
                let grew_hook = Arc::clone(&grew_once);
                let mut budget = linux_git::ShadowCopyBudget::with_limits(
                    base_bytes + 100,
                    base_files,
                    deadline,
                    &cancelled,
                )
                .with_ficlone_override(Arc::new(move |dst_fd, src_fd| {
                    copy_fd_contents(dst_fd, src_fd);
                    if !grew_hook.swap(true, Ordering::SeqCst) {
                        let extra = [b'Y'; 50];
                        let w = unsafe {
                            libc::write(
                                dst_fd.as_raw_fd(),
                                extra.as_ptr().cast::<libc::c_void>(),
                                extra.len(),
                            )
                        };
                        assert_eq!(w as usize, extra.len());
                    }
                    true
                }));

                let shadow =
                    linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut budget)
                        .expect("growth within headroom must succeed");
                assert_eq!(
                    budget.bytes_remaining, 50,
                    "budget must be charged actual post-FICLONE dst size (+50), not stale expected_size"
                );
                drop(shadow);
            }

            // Case 3: Hardlink added to source file during FICLONE fails closed with
            // `GitMetadataOutsideRoot` and cleans up shadow dir.
            {
                let captured_root = Arc::new(Mutex::new(None::<PathBuf>));
                let captured_hook = Arc::clone(&captured_root);
                let linked_once = Arc::new(AtomicBool::new(false));
                let linked_hook = Arc::clone(&linked_once);
                let alias_path = fx.outside.join("ficlone-hl-alias");

                let mut budget = linux_git::ShadowCopyBudget::with_limits(
                    MAX_SHADOW_TOTAL_BYTES,
                    MAX_SHADOW_FILES,
                    deadline,
                    &cancelled,
                )
                .with_ficlone_override(Arc::new(move |dst_fd, src_fd| {
                    *captured_hook.lock().unwrap() = Some(capture_shadow_root(dst_fd));
                    copy_fd_contents(dst_fd, src_fd);
                    if !linked_hook.swap(true, Ordering::SeqCst) {
                        let src_path =
                            std::fs::read_link(format!("/proc/self/fd/{}", src_fd.as_raw_fd()))
                                .unwrap();
                        std::fs::hard_link(&src_path, &alias_path).unwrap();
                    }
                    true
                }));

                let res =
                    linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut budget);
                assert_eq!(res.err(), Some(GitOpError::GitMetadataOutsideRoot));
                let _ = std::fs::remove_file(fx.outside.join("ficlone-hl-alias"));
                let shadow_root = captured_root.lock().unwrap().clone().unwrap();
                assert!(!shadow_root.exists());
            }

            // Case 4: Cancellation or deadline expiry during the call fails closed once it returns.
            for (cancel, clone_succeeded) in [(true, true), (true, false), (false, true)] {
                let captured_root = Arc::new(Mutex::new(None::<PathBuf>));
                let captured_hook = Arc::clone(&captured_root);
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_hook = Arc::clone(&cancel_flag);
                let deadline = Instant::now() + Duration::from_secs(1);
                let mut budget = linux_git::ShadowCopyBudget::with_limits(
                    MAX_SHADOW_TOTAL_BYTES,
                    MAX_SHADOW_FILES,
                    deadline,
                    &cancel_flag,
                )
                .with_ficlone_override(Arc::new(move |dst_fd, src_fd| {
                    let shadow_root = capture_shadow_root(dst_fd);
                    if clone_succeeded {
                        copy_fd_contents(dst_fd, src_fd);
                    }
                    if cancel {
                        cancel_hook.store(true, Ordering::Release);
                    } else {
                        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    }
                    assert!(shadow_root.is_dir());
                    *captured_hook.lock().unwrap() = Some(shadow_root);
                    clone_succeeded
                }));

                let res =
                    linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut budget);
                assert_eq!(res.err(), Some(GitOpError::Timeout));
                let shadow_root = captured_root.lock().unwrap().clone().unwrap();
                assert!(!shadow_root.exists());
            }
        }

        #[test]
        fn real_ficlone_charges_cloned_index_size_and_keeps_snapshot_private() {
            use std::io::Write;
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;

            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
            // Both the repository fixture and the shadow are on the test's TMPDIR mount.
            let source_dir = tempfile::tempdir().unwrap();
            let head = b"ref: refs/heads/main\n";
            std::fs::write(source_dir.path().join("HEAD"), head).unwrap();
            std::fs::create_dir(source_dir.path().join("objects")).unwrap();
            let index_path = source_dir.path().join("index");
            let initial = [b'I'; 8192];
            let extra = [b'X'; 8192];
            std::fs::write(&index_path, initial).unwrap();
            let index = std::fs::OpenOptions::new()
                .append(true)
                .open(&index_path)
                .unwrap();
            index
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000))
                .unwrap();
            let index_mtime = index.metadata().unwrap().modified().unwrap();
            let dir = std::fs::File::open(source_dir.path()).unwrap();
            let dev = dir.metadata().unwrap().dev();
            let src = linux_git::ShadowSource {
                gitdir_fd: dir.as_fd(),
                gitdir_dev: dev,
                commondir_fd: dir.as_fd(),
                commondir_dev: dev,
                is_worktree: false,
            };
            let cfg = SafeGitConfigSummary::default();
            let cancelled = AtomicBool::new(false);
            let cloned = Arc::new(AtomicBool::new(false));
            let clone_observed = Arc::clone(&cloned);
            let mut budget = linux_git::ShadowCopyBudget::with_limits(
                (cfg.render_shadow_config().len() + head.len() + initial.len() + extra.len())
                    as u64,
                3,
                Instant::now() + Duration::from_secs(5),
                &cancelled,
            )
            .with_ficlone_override(Arc::new(move |dst_fd, src_fd| {
                // Grow the only file on this copy path after its initial fstat, then clone it.
                (&index).write_all(&extra).unwrap();
                match linux_git::ficlone_file(dst_fd, src_fd) {
                    Ok(()) => {
                        clone_observed.store(true, Ordering::Release);
                        true
                    }
                    Err(err)
                        if matches!(
                            err.raw_os_error(),
                            Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EXDEV)
                        ) =>
                    {
                        eprintln!(
                            "SKIP real FICLONE success path on the test temp filesystem: {err}"
                        );
                        false
                    }
                    Err(err) => panic!("unexpected FICLONE failure: {err}"),
                }
            }));

            let shadow = linux_git::build_shadow_git_dir_with_budget(&src, &cfg, &mut budget)
                .expect("exact post-copy byte and file budgets must succeed");
            assert_eq!(budget.bytes_remaining, 0);
            assert_eq!(budget.files_remaining, 0);
            let shadow_index = shadow.path.join("index");
            let metadata = shadow_index.metadata().unwrap();
            assert_eq!(metadata.modified().unwrap(), index_mtime);
            assert_eq!(metadata.nlink(), 1);
            std::fs::write(&index_path, b"rewritten source").unwrap();
            assert_eq!(
                std::fs::read(&shadow_index).unwrap(),
                [initial, extra].concat()
            );
            let shadow_root = shadow.path.clone();
            drop(shadow);
            assert!(!shadow_root.exists());

            if cloned.load(Ordering::Acquire) {
                eprintln!("real FICLONE succeeded on the test temp filesystem");
            }
        }

        #[test]
        fn linked_reftable_worktree_shadow_budget_accounts_for_commondir_and_exact_caps() {
            let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;

            fn count_files_and_bytes(dir: &Path) -> (usize, u64) {
                let mut files = 0usize;
                let mut bytes = 0u64;
                for entry in std::fs::read_dir(dir).unwrap() {
                    let p = entry.unwrap().path();
                    let meta = std::fs::symlink_metadata(&p).unwrap();
                    if meta.is_dir() {
                        let (cf, cb) = count_files_and_bytes(&p);
                        files += cf;
                        bytes += cb;
                    } else if meta.is_file() {
                        files += 1;
                        bytes += meta.len();
                    }
                }
                (files, bytes)
            }

            let fx = UnitGitFixture::new("wt-rt-budget");
            let main_repo = fx.allowed_dir.join("main-rt-budget");
            std::fs::create_dir_all(&main_repo).unwrap();
            clean_git(&main_repo, &["init", "--ref-format=reftable", "-b", "main"]);
            std::fs::write(main_repo.join("a.txt"), "rt-budget-v1\n").unwrap();
            clean_git(&main_repo, &["add", "a.txt"]);
            clean_git(&main_repo, &["commit", "-m", "rt-init"]);

            std::fs::remove_dir(&fx.workspace).unwrap();
            clean_git(
                &main_repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "wt-rt-budget-b",
                    fx.workspace.to_str().unwrap(),
                    "HEAD",
                ],
            );

            let wt_gitdir = PathBuf::from(
                std::fs::read_to_string(fx.workspace.join(".git"))
                    .unwrap()
                    .trim()
                    .strip_prefix("gitdir: ")
                    .unwrap(),
            );
            let commondir = main_repo.join(".git");
            let gd_file = std::fs::File::open(&wt_gitdir).unwrap();
            let cd_file = std::fs::File::open(&commondir).unwrap();
            let src = linux_git::ShadowSource {
                gitdir_fd: gd_file.as_fd(),
                gitdir_dev: gd_file.metadata().unwrap().dev(),
                commondir_fd: cd_file.as_fd(),
                commondir_dev: cd_file.metadata().unwrap().dev(),
                is_worktree: true,
            };
            let cfg_summary = SafeGitConfigSummary {
                refstorage: Some("reftable"),
                ..SafeGitConfigSummary::default()
            };
            let cancelled = AtomicBool::new(false);
            let deadline = Instant::now() + Duration::from_secs(5);

            // 1. Build shadow and confirm synthesized `wt/commondir` exists AND is counted in budget.
            let mut full_budget = linux_git::ShadowCopyBudget::with_limits(
                MAX_SHADOW_TOTAL_BYTES,
                MAX_SHADOW_FILES,
                deadline,
                &cancelled,
            );
            let shadow =
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut full_budget)
                    .expect("linked reftable shadow build must succeed");
            let shadow_path = shadow.path.clone();
            assert_eq!(
                std::fs::read_to_string(shadow_path.join("wt/commondir")).unwrap(),
                "../common\n"
            );
            let used_files = MAX_SHADOW_FILES - full_budget.files_remaining;
            let used_bytes = MAX_SHADOW_TOTAL_BYTES - full_budget.bytes_remaining;
            let (actual_files, actual_bytes) = count_files_and_bytes(&shadow_path);
            assert_eq!(
                used_files, actual_files,
                "linked reftable budget file count must include synthesized wt/commondir + config + HEAD + exclude"
            );
            assert_eq!(
                used_bytes, actual_bytes,
                "linked reftable budget byte count must include synthesized wt/commondir + config + HEAD + exclude"
            );
            drop(shadow);
            assert!(!shadow_path.exists());

            // 2. Exact cap succeeds (`remaining == 0`); `cap - 1` fails closed for both files and bytes.
            let mut exact = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes,
                actual_files,
                deadline,
                &cancelled,
            );
            let ok_shadow =
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut exact)
                    .expect("exact linked reftable budget must succeed");
            assert_eq!(exact.files_remaining, 0);
            assert_eq!(exact.bytes_remaining, 0);
            drop(ok_shadow);

            let mut short_files = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes,
                actual_files - 1,
                deadline,
                &cancelled,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut short_files)
                    .err(),
                Some(GitOpError::GitFailed)
            );

            let mut short_bytes = linux_git::ShadowCopyBudget::with_limits(
                actual_bytes - 1,
                actual_files,
                deadline,
                &cancelled,
            );
            assert_eq!(
                linux_git::build_shadow_git_dir_with_budget(&src, &cfg_summary, &mut short_bytes)
                    .err(),
                Some(GitOpError::GitFailed)
            );
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod reference_engine_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn clean_git(dir: &Path, args: &[&str]) {
        let output = Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run clean git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn setup() -> (tempfile::TempDir, ReferenceVerificationEngine, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let allowed = temp.path().join("allowed");
        let workspace = allowed.join("project");
        let instance_root = temp.path().join("instance-root");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&instance_root).unwrap();
        let allowed = std::fs::canonicalize(&allowed).unwrap();
        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let definition = InstanceDef {
            id: "opencode-work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: PathBuf::from("/bin/false"),
            root: instance_root,
            allowed_directories: vec![allowed],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(current_system_account().unwrap()),
        };
        (
            temp,
            ReferenceVerificationEngine::new(vec![definition]),
            workspace,
        )
    }

    #[tokio::test]
    async fn reference_engine_enforces_concurrency_limit_and_releases_permits() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
            .lock()
            .await;
        let (temp, engine, workspace) = setup();
        let tracker = Arc::new(GitConcurrencyTracker::new(1, 2));
        let first = tracker.try_acquire("session-a").expect("first permit");
        assert!(tracker.try_acquire("session-a").is_none());
        let second = tracker.try_acquire("session-b").expect("second session");
        assert!(tracker.try_acquire("session-c").is_none());
        assert_eq!(tracker.counts("session-a"), (1, 2));
        drop(first);
        assert_eq!(tracker.counts("session-a"), (0, 1));
        assert!(tracker.try_acquire("session-c").is_some());
        drop(second);
        let engine = engine.with_concurrency_limits(1, 1);
        std::fs::write(workspace.join("note.txt"), "bounded permit\n").unwrap();
        let digest = sha256_hex(b"bounded permit\n");
        let held = engine
            .concurrency
            .try_acquire("other_session")
            .expect("global permit");
        let blocked = engine
            .verify_file_reference(
                "opencode-work",
                "session-a",
                &workspace,
                "note.txt",
                &digest,
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(blocked, Err(ReferenceVerifyError::QueryFailed));
        assert_eq!(engine.active_worker_counts("session-a"), (0, 1));
        drop(held);
        let ok = engine
            .verify_file_reference(
                "opencode-work",
                "session-a",
                &workspace,
                "note.txt",
                &digest,
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(ok, Ok(()));
        assert_eq!(engine.active_worker_counts("session-a"), (0, 0));
        drop(temp);
    }

    #[tokio::test]
    async fn reference_engine_zero_budget_fails_closed_and_releases_worker() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
            .lock()
            .await;
        let (temp, engine, workspace) = setup();
        clean_git(&workspace, &["init", "-q"]);
        std::fs::write(workspace.join("tracked.txt"), "line1\n").unwrap();
        clean_git(&workspace, &["add", "tracked.txt"]);
        clean_git(&workspace, &["commit", "-q", "-m", "initial"]);
        std::fs::write(workspace.join("tracked.txt"), "line2\n").unwrap();
        let slow = temp.path().join("slow-git-zero.sh");
        std::fs::write(&slow, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let engine = engine.with_git_binary(slow);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            engine.verify_diff_reference(
                "opencode-work",
                "session-zero",
                &workspace,
                GitDiffScope::Unstaged,
                "",
                "index_to_worktree",
                &"a".repeat(64),
                Duration::from_millis(1),
            ),
        )
        .await
        .expect("zero/small budget must finish before 2s");
        assert_eq!(result, Err(ReferenceVerifyError::QueryFailed));
        for _ in 0..150 {
            if engine.active_worker_counts("session-zero") == (0, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.active_worker_counts("session-zero"), (0, 0));
        drop(temp);
    }

    #[tokio::test]
    async fn reference_engine_cancels_slow_git_worker_on_budget_and_future_drop() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK
            .lock()
            .await;
        let (temp, engine, workspace) = setup();
        clean_git(&workspace, &["init", "-q"]);
        std::fs::write(workspace.join("tracked.txt"), "line1\n").unwrap();
        clean_git(&workspace, &["add", "tracked.txt"]);
        clean_git(&workspace, &["commit", "-q", "-m", "initial"]);
        std::fs::write(workspace.join("tracked.txt"), "line2\n").unwrap();
        let slow = temp.path().join("slow-git.sh");
        std::fs::write(&slow, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let engine = engine.with_git_binary(slow).with_concurrency_limits(1, 1);
        let digest = "a".repeat(64);

        // Internal deadline is truncated to remaining_budget and cancels/reaps
        // the blocked process group before returning fail-closed.
        let budgeted = tokio::time::timeout(
            Duration::from_secs(2),
            engine.verify_diff_reference(
                "opencode-work",
                "session-slow",
                &workspace,
                GitDiffScope::Unstaged,
                "",
                "index_to_worktree",
                &digest,
                Duration::from_millis(150),
            ),
        )
        .await
        .expect("budget bound must finish before 2s");
        assert_eq!(budgeted, Err(ReferenceVerifyError::QueryFailed));
        for _ in 0..150 {
            if engine.active_worker_counts("session-slow") == (0, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.active_worker_counts("session-slow"), (0, 0));

        // Dropping the outer future also sets CancelOnDrop immediately instead
        // of leaving the git child alive for the full 5s git timeout.
        let dropped = tokio::time::timeout(
            Duration::from_millis(100),
            engine.verify_diff_reference(
                "opencode-work",
                "session-slow",
                &workspace,
                GitDiffScope::Unstaged,
                "",
                "index_to_worktree",
                &digest,
                Duration::from_secs(5),
            ),
        )
        .await;
        assert!(dropped.is_err(), "outer future should be dropped");
        for _ in 0..150 {
            if engine.active_worker_counts("session-slow") == (0, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.active_worker_counts("session-slow"), (0, 0));
        drop(temp);
    }
}
