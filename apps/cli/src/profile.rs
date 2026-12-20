use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub server: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Profile")
            .field("server", &self.server)
            .field("token", &"[REDACTED]")
            .field("ca_cert", &self.ca_cert)
            .finish()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProfileFile {
    #[serde(default)]
    profiles: std::collections::BTreeMap<String, Profile>,
}

pub fn default_path() -> PathBuf {
    std::env::var_os("CLOWDER_PROFILE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config/clowder/profiles.json"))
                .unwrap_or_else(|| PathBuf::from("profiles.json"))
        })
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > 64
        || name
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("invalid_profile_name".into());
    }
    Ok(())
}

pub fn validate_server(server: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(server).map_err(|_| "invalid_server_url")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("https_origin_required".into());
    }
    Ok(())
}

fn validate_profile(profile: &Profile) -> Result<(), String> {
    validate_server(&profile.server)?;
    if profile.token.is_empty() || profile.token.chars().any(char::is_control) {
        return Err("invalid_token".into());
    }
    Ok(())
}

fn parent_path(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn absolute_without_parent(path: &Path) -> Result<PathBuf, String> {
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("profile_path_unsafe".into());
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| error.to_string())?
            .join(path))
    }
}

fn inspect_parent(parent: &Path, create: bool) -> Result<(), String> {
    let absolute = absolute_without_parent(parent)?;
    let mut current = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return Err("profile_path_unsafe".into()),
            std::path::Component::Normal(part) => {
                current.push(part);
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() || !metadata.is_dir() {
                            return Err("profile_parent_unsafe".into());
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
                        std::fs::create_dir(&current).map_err(|error| error.to_string())?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(
                                &current,
                                std::fs::Permissions::from_mode(0o700),
                            )
                            .map_err(|error| error.to_string())?;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
    }
    Ok(())
}

pub fn validate_destination(path: &Path) -> Result<(), String> {
    absolute_without_parent(path)?;
    inspect_parent(parent_path(path), false)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err("profile_path_unsafe".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}

fn read_secure(path: &Path) -> Result<Vec<u8>, String> {
    absolute_without_parent(path)?;
    inspect_parent(parent_path(path), false)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "profile_not_found".to_owned()
        } else {
            error.to_string()
        }
    })?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("profile_not_regular".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err("profile_permissions_invalid".into());
        }
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    let mut reader = file;
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

pub fn load(path: &Path, name: &str) -> Result<Profile, String> {
    validate_name(name)?;
    let bytes = read_secure(path)?;
    let file: ProfileFile = serde_json::from_slice(&bytes).map_err(|_| "profile_invalid")?;
    let profile = file
        .profiles
        .get(name)
        .cloned()
        .ok_or_else(|| "profile_not_found".to_owned())?;
    validate_profile(&profile)?;
    Ok(profile)
}

pub fn save_atomic(path: &Path, name: &str, profile: &Profile) -> Result<(), String> {
    validate_name(name)?;
    validate_profile(profile)?;
    absolute_without_parent(path)?;
    let parent = parent_path(path);
    inspect_parent(parent, true)?;
    let mut file = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err("profile_path_unsafe".into());
        }
        Ok(_) => {
            let bytes = read_secure(path)?;
            serde_json::from_slice(&bytes).map_err(|_| "profile_invalid")?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProfileFile::default(),
        Err(error) => return Err(error.to_string()),
    };
    file.profiles.insert(name.to_owned(), profile.clone());
    let bytes = serde_json::to_vec_pretty(&file).map_err(|_| "profile_serialize")?;
    let suffix = rand::random::<u128>();
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("profile"),
        suffix
    ));
    let result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut output = options.open(&tmp).map_err(|error| error.to_string())?;
        use std::io::Write;
        output
            .write_all(&bytes)
            .map_err(|error| error.to_string())?;
        output.sync_all().map_err(|error| error.to_string())?;
        drop(output);
        std::fs::rename(&tmp, path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Profile {
        Profile {
            server: "https://example.test/".into(),
            token: "secret".into(),
            ca_cert: None,
        }
    }

    #[test]
    fn atomic_profile_is_private_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        save_atomic(&path, "工作", &sample()).unwrap();
        assert_eq!(load(&path, "工作").unwrap().token, "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn load_rejects_insecure_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(
            &path,
            r#"{"profiles":{"work":{"server":"http://example.test/","token":"secret"}}}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(load(&path, "work").unwrap_err(), "https_origin_required");
    }
    #[cfg(unix)]
    #[test]
    fn symlink_and_permissions_are_rejected() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::write(&real, b"{}").unwrap();
        let link = dir.path().join("profiles");
        symlink(&real, &link).unwrap();
        assert!(save_atomic(&link, "x", &sample()).is_err());
        let path = dir.path().join("plain");
        save_atomic(&path, "x", &sample()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path, "x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn profile_paths_reject_parent_traversal_and_dangling_links_without_side_effects() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load(&parent.join("missing.json"), "work").is_err());
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(validate_destination(&parent.join("..").join("escape.json")).is_err());

        let target = dir.path().join("missing-target");
        let dangling = dir.path().join("dangling.json");
        symlink(&target, &dangling).unwrap();
        assert!(save_atomic(&dangling, "work", &sample()).is_err());
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let outside = dir.path().join("outside");
        let link_parent = dir.path().join("link-parent");
        symlink(&outside, &link_parent).unwrap();
        assert!(validate_destination(&link_parent.join("new").join("profiles.json")).is_err());
        assert!(!outside.exists());
    }

    #[test]
    fn bare_relative_profile_path_uses_current_directory_without_creating_it() {
        assert!(load(Path::new("profiles.json"), "work").is_err());
    }

    #[test]
    fn profile_debug_redacts_token() {
        let rendered = format!("{:?}", sample());
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("REDACTED"));
    }
}
