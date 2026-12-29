//! Windows offline inspection accepts a strict subset of the shared catalog.
use super::{InstanceDef, InstancesFile};

#[cfg(all(windows, target_arch = "x86_64"))]
mod account;
#[cfg(all(windows, target_arch = "x86_64"))]
mod paths;

#[cfg(all(windows, target_arch = "x86_64"))]
pub fn inspect_windows_instance(
    scope: &std::ffi::OsStr,
    input: impl std::io::Read,
) -> Result<(), &'static str> {
    let account = account::ordinary_user().ok_or("system_account")?;
    let scope = scope.to_str().ok_or("--inspect-root")?;
    let def = parse(input, &account, scope)?;
    paths::verify(scope, &def)
}

fn parse(
    input: impl std::io::Read,
    account: &str,
    scope: &str,
) -> Result<InstanceDef, &'static str> {
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut input.take(LIMIT + 1), &mut bytes).map_err(|_| "instances")?;
    if bytes.len() as u64 > LIMIT {
        return Err("instances");
    }
    let catalog: InstancesFile = serde_json::from_slice(&bytes).map_err(|_| "instances")?;
    let [def]: [InstanceDef; 1] = catalog.instances.try_into().map_err(|_| "instances")?;
    if account.is_empty() || def.system_account.as_deref() != Some(account) {
        return Err("system_account");
    }
    if !super::is_valid_instance_id(&def.id)
        || def.tool != super::TOOL_OPENCODE
        || !def.args.is_empty()
        || !def.env_allowlist.is_empty()
        || !def.config_sources.is_empty()
        || !def.allowed_git_metadata_roots.is_empty()
    {
        return Err("instances");
    }
    if !local_path(scope) {
        return Err("--inspect-root");
    }
    let inside = |path: &std::path::Path| {
        path.to_str().is_some_and(|s| {
            local_path(s)
                && s.strip_prefix(scope)
                    .is_some_and(|tail| tail.is_empty() || tail.starts_with('\\'))
        })
    };
    if !inside(&def.root) {
        return Err("root");
    }
    if def.allowed_directories.is_empty()
        || !def.allowed_directories.iter().all(|path| inside(path))
    {
        return Err("allowed_directories");
    }
    let binary = def.binary.to_str().ok_or("binary")?;
    let name = binary
        .rsplit('\\')
        .next()
        .ok_or("binary")?
        .to_ascii_lowercase();
    if !inside(&def.binary)
        || binary == scope
        || name
            .strip_suffix(".exe")
            .is_none_or(|stem| stem.is_empty() || super::launch::rejected_entry_basename(stem))
    {
        return Err("binary");
    }
    Ok(def)
}

// Check the original spelling before any Path normalization, even on Windows.
fn local_path(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic())
        && text.len() <= 4096
        && text[3..].split('\\').all(|part| {
            let base = part
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.contains(['/', ':', '?', '*', '"', '<', '>', '|'])
                && !part.chars().any(char::is_control)
                && !matches!(
                    base.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !base
                    .strip_prefix("COM")
                    .or_else(|| base.strip_prefix("LPT"))
                    .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const SCOPE: &str = r"C:\测试 目录";
    fn instance() -> Value {
        json!({"id":"work","binary":r"C:\测试 目录\probe.exe","system_account":"local",
          "root":SCOPE,"allowed_directories":[r"C:\测试 目录\workspace"]})
    }

    fn check(instances: Value) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec(&json!({"instances":instances})).unwrap();
        parse(bytes.as_slice(), "local", SCOPE).map(drop)
    }

    #[test]
    fn requires_one_instance_bound_to_the_verified_account() {
        assert_eq!(check(json!([instance()])), Ok(()));
        for account in [Value::Null, json!(""), json!("other")] {
            let mut def = instance();
            def["system_account"] = account;
            assert_eq!(check(json!([def])), Err("system_account"));
        }
        assert_eq!(check(json!([instance(), instance()])), Err("instances"));
    }

    #[test]
    fn refuses_ambiguous_or_out_of_scope_paths_before_access() {
        for path in [
            r"\\host\share",
            r"\\?\C:\测试 目录",
            r"\\.\pipe\test",
            r"C:relative",
            r"C:\测试 目录2",
            r"C:\测试 目录\..\outside",
            r"C:\测试 目录\.\work",
            r"C:\测试 目录\work.",
            r"C:\测试 目录\work ",
            r"C:\测试 目录\nul.txt",
            r"C:\测试 目录\work:ads",
            r"C:\测试 目录\\work",
            r"C:\测试 目录\work/test",
        ] {
            for field in ["root", "binary", "allowed_directories"] {
                let mut def = instance();
                def[field] = if field == "allowed_directories" {
                    json!([SCOPE, path])
                } else {
                    json!(path)
                };
                assert_eq!(check(json!([def])), Err(field), "{path}");
            }
        }
        for binary in ["cmd.exe", "PowerShell.EXE", "probe.bat"] {
            let mut def = instance();
            def["binary"] = json!(format!(r"{SCOPE}\{binary}"));
            assert_eq!(check(json!([def])), Err("binary"));
        }
    }

    #[test]
    fn rejects_unverified_tool_options_without_reporting_their_values() {
        for (field, value) in [
            ("id", json!("..")),
            ("tool", json!("codex")),
            ("args", json!(["private"])),
            ("env_allowlist", json!(["private"])),
            (
                "config_sources",
                json!([{"kind":"opencode_global","path":"private"}]),
            ),
            ("allowed_git_metadata_roots", json!(["private"])),
        ] {
            let mut def = instance();
            def[field] = value;
            assert_eq!(check(json!([def])), Err("instances"));
        }
    }
}
