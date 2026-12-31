// The shared fake-server helper exposes more methods than this test binary uses.
#[allow(dead_code)]
mod support;

use clowder_daemon::targets::{InstanceDef, TargetRegistry, load_instances};
use clowder_protocol::{
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
    TARGET_RESPONSE_TYPE, TargetRequest,
};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use support::{FakeHandle, start_fake};
use tempfile::TempDir;

fn effective_account() -> String {
    clowder_daemon::targets::current_system_account().expect("effective OS account")
}

fn other_account() -> String {
    let effective = effective_account();
    if effective == "other-test-account" {
        "another-test-account".to_owned()
    } else {
        "other-test-account".to_owned()
    }
}

fn request(action: &str, instance: Option<&str>, directory: Option<&str>) -> TargetRequest {
    TargetRequest {
        message_type: TARGET_REQUEST_TYPE.into(),
        request_id: "tgt_test".into(),
        environment_id: "env_pair".into(),
        action: action.into(),
        instance_id: instance.map(str::to_owned),
        directory: directory.map(str::to_owned),
        expected_system_account: Some(effective_account()),
    }
}

fn script_for(work: &Path, base_url: &str) -> std::path::PathBuf {
    let script = work.join("fake-opencode.sh");
    let body = format!(
        "#!/bin/sh\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        base_url
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn instance_config_rejects_duplicates_unknown_tools_and_relative_roots() {
    let work = TempDir::new().unwrap();
    let write = |name: &str, body: serde_json::Value| {
        let path = work.path().join(name);
        std::fs::write(&path, body.to_string()).unwrap();
        path
    };
    let valid = write(
        "valid.json",
        json!({"instances": [{
            "id": "opencode-work", "tool": "opencode", "binary": "/usr/bin/opencode",
            "root": work.path().join("root").to_string_lossy(),
            "allowed_directories": [work.path().to_string_lossy()]
        }]}),
    );
    let loaded = load_instances(&valid).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "opencode-work");

    let duplicate = write(
        "duplicate.json",
        json!({"instances": [
            {"id": "a", "binary": "/usr/bin/opencode", "root": "/tmp/a"},
            {"id": "a", "binary": "/usr/bin/opencode", "root": "/tmp/b"}
        ]}),
    );
    assert!(load_instances(&duplicate).is_err());

    let unknown_tool = write(
        "unknown.json",
        json!({"instances": [{"id": "a", "tool": "shell", "binary": "/usr/bin/opencode", "root": "/tmp/a"}]}),
    );
    assert!(load_instances(&unknown_tool).is_err());

    let relative = write(
        "relative.json",
        json!({"instances": [{"id": "a", "binary": "/usr/bin/opencode", "root": "relative/root"}]}),
    );
    assert!(load_instances(&relative).is_err());

    for unsafe_id in [".", ".."] {
        let path = write(
            &format!("unsafe-{unsafe_id}.json"),
            json!({"instances": [{
                "id": unsafe_id, "binary": "/usr/bin/opencode",
                "root": work.path().join("root").to_string_lossy()
            }]}),
        );
        assert!(
            load_instances(&path).is_err(),
            "instance id {unsafe_id} must be rejected"
        );
    }

    let relative_binary = write(
        "relative-binary.json",
        json!({"instances": [{
            "id": "a", "binary": "bin/opencode",
            "root": work.path().join("root").to_string_lossy()
        }]}),
    );
    assert!(load_instances(&relative_binary).is_err());
}

#[tokio::test]
async fn instance_directory_only_lists_account_bound_instances_and_rejects_wrong_env_or_account() {
    let work = TempDir::new().unwrap();
    let definitions = vec![
        InstanceDef {
            id: "work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: "/bin/sh".into(),
            root: work.path().join("root-work"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "other-account".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: "/bin/sh".into(),
            root: work.path().join("root-other"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(other_account()),
        },
        InstanceDef {
            id: "missing".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: work.path().join("does-not-exist"),
            root: work.path().join("root-missing"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: None,
        },
    ];
    let mut registry = TargetRegistry::new("env_pair", effective_account(), definitions);

    let listed = registry
        .handle(request(TARGET_ACTION_LIST_INSTANCES, None, None))
        .await;
    assert_eq!(listed.message_type, TARGET_RESPONSE_TYPE);
    assert!(listed.ok);
    assert_eq!(listed.environment_id, "env_pair");
    assert_eq!(listed.action, TARGET_ACTION_LIST_INSTANCES);
    let ids: Vec<_> = listed
        .instances
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ids, vec!["work", "missing"]);
    assert!(
        listed
            .instances
            .iter()
            .all(|item| item.system_account == effective_account())
    );
    assert_eq!(listed.instances[0].status, "available");
    assert_eq!(listed.instances[1].status, "not_installed");

    let wrong_env = registry
        .handle(TargetRequest {
            environment_id: "env_other".into(),
            ..request(TARGET_ACTION_LIST_INSTANCES, None, None)
        })
        .await;
    assert!(!wrong_env.ok);
    assert_eq!(wrong_env.error.as_deref(), Some("environment_mismatch"));

    let wrong_account = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("other-account"),
            Some(&work.path().to_string_lossy()),
        ))
        .await;
    assert!(!wrong_account.ok);
    assert_eq!(wrong_account.error.as_deref(), Some("account_mismatch"));

    let unknown = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("unknown"),
            Some(&work.path().to_string_lossy()),
        ))
        .await;
    assert_eq!(unknown.error.as_deref(), Some("instance_not_found"));

    let outside = TempDir::new().unwrap();
    let outside_path = outside.path().to_path_buf();
    let rejected = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("missing"),
            Some(&outside_path.to_string_lossy()),
        ))
        .await;
    assert!(!rejected.ok);
    assert_eq!(rejected.error.as_deref(), Some("invalid_directory"));
    assert_eq!(rejected.instance_id.as_deref(), Some("missing"));
    assert_eq!(
        rejected.directory.as_deref(),
        Some(outside_path.to_string_lossy().as_ref())
    );

    let missing_tool = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("missing"),
            Some(&work.path().to_string_lossy()),
        ))
        .await;
    assert_eq!(missing_tool.error.as_deref(), Some("not_installed"));
}

async fn registry_with_fake(work: &TempDir, fake: &FakeHandle) -> TargetRegistry {
    let binary = script_for(work.path(), &fake.base_url());
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary,
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    }];
    TargetRegistry::new("env_pair", effective_account(), definitions)
}

#[tokio::test]
async fn directory_check_returns_live_capabilities_and_real_variants_only() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    fake.state.lock().unwrap().models = json!({"data": [
        {"id": "glm--glm-5.4", "providerID": "litellm", "name": "GLM 5.4", "enabled": true, "status": "active", "variants": ["low", "high"], "capabilities": {"tools": true}},
        {"id": "no-tools", "providerID": "litellm", "name": "No Tools", "enabled": true, "status": "active", "variants": [], "capabilities": {"tools": false}},
        {"id": "disabled", "providerID": "litellm", "name": "Disabled", "enabled": false, "status": "active", "variants": [], "capabilities": {"tools": true}},
        {"id": "old", "providerID": "litellm", "name": "Old", "enabled": true, "status": "deprecated", "variants": [], "capabilities": {"tools": true}}
    ]});
    let mut registry = registry_with_fake(&work, &fake).await;
    let directory = work.path().to_string_lossy().into_owned();
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(response.ok, "{response:?}");
    assert_eq!(response.environment_id, "env_pair");
    assert_eq!(response.instance_id.as_deref(), Some("opencode-work"));
    assert_eq!(response.directory.as_deref(), Some(directory.as_str()));
    let expected_canonical = std::fs::canonicalize(work.path()).unwrap();
    assert_eq!(
        response.canonical_directory.as_deref(),
        Some(expected_canonical.to_string_lossy().as_ref())
    );
    assert_eq!(response.interactions, vec!["permission", "question"]);
    assert_eq!(response.models.len(), 2);
    assert_eq!(response.models[0].id, "glm--glm-5.4");
    assert_eq!(response.models[0].variants, vec!["low", "high"]);
    assert!(response.models[0].tools);
    assert_eq!(response.models[1].id, "no-tools");
    assert!(response.models[1].variants.is_empty());
    assert!(!response.models[1].tools);
    let requests = fake.requests();
    assert!(requests.iter().any(|(method, path, _)| {
        method == "GET" && path.starts_with("/api/model?location%5Bdirectory%5D=")
    }));
    assert!(
        requests
            .iter()
            .any(|(method, path, _)| method == "GET" && path == "/api/info")
    );
}

#[tokio::test]
async fn directory_check_maps_missing_login_and_symlink_escape_without_leaking_details() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    fake.state.lock().unwrap().models_status = 401;
    let mut registry = registry_with_fake(&work, &fake).await;
    let directory = work.path().to_string_lossy().into_owned();
    let login = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(!login.ok);
    assert_eq!(login.error.as_deref(), Some("login_unavailable"));
    assert!(login.models.is_empty());

    let outside = TempDir::new().unwrap();
    let link = work.path().join("escape");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    let escaped = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&link.to_string_lossy()),
        ))
        .await;
    assert_eq!(escaped.error.as_deref(), Some("invalid_directory"));

    let mut missing = TargetRegistry::new(
        "env_pair",
        effective_account(),
        vec![InstanceDef {
            id: "missing".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: work.path().join("not-installed"),
            root: work.path().join("root"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }],
    );
    let result = missing
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("missing"),
            Some(&directory),
        ))
        .await;
    assert_eq!(result.error.as_deref(), Some("not_installed"));
}

fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test]
async fn dropping_registry_stops_launched_instance_process() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let pid_file = work.path().join("fake-opencode.pid");
    let script = work.path().join("fake-opencode-pid.sh");
    let body = format!(
        "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        pid_file.display(),
        fake.base_url()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut registry = TargetRegistry::new(
        "env_pair",
        effective_account(),
        vec![InstanceDef {
            id: "opencode-work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: script,
            root: work.path().join("instance-root"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }],
    );
    let directory = work.path().to_string_lossy().into_owned();
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(response.ok, "{response:?}");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(pid), "launched instance should be running");
    drop(registry);
    for _ in 0..40 {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("launched isolated instance {pid} survived registry drop");
}

#[tokio::test]
async fn failed_tool_start_is_reported_as_tool_unavailable_not_not_installed() {
    let work = TempDir::new().unwrap();
    let script = work.path().join("broken-opencode.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut registry = TargetRegistry::new(
        "env_pair",
        effective_account(),
        vec![InstanceDef {
            id: "opencode-work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: script,
            root: work.path().join("instance-root"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }],
    );
    let directory = work.path().to_string_lossy().into_owned();
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(!response.ok);
    assert_eq!(response.error.as_deref(), Some("tool_unavailable"));
}

#[tokio::test]
async fn executable_check_uses_effective_identity_permissions() {
    let work = TempDir::new().unwrap();
    let make = |name: &str, mode: u32| {
        let path = work.path().join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    let executable = make("exec-700.sh", 0o700);
    let no_owner_exec = make("owner-no-exec-601.sh", 0o601);
    let unreadable_exec = make("no-exec-644.sh", 0o644);
    let definitions = vec![
        InstanceDef {
            id: "ok".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: executable,
            root: work.path().join("root-ok"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "owner-no-exec".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: no_owner_exec,
            root: work.path().join("root-owner"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "no-exec".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: unreadable_exec,
            root: work.path().join("root-none"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
    ];
    let mut registry = TargetRegistry::new("env_pair", effective_account(), definitions);
    let listed = registry
        .handle(request(TARGET_ACTION_LIST_INSTANCES, None, None))
        .await;
    assert!(listed.ok);
    let status = |id: &str| {
        listed
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .map(|instance| instance.status.as_str())
            .unwrap()
    };
    assert_eq!(status("ok"), "available");
    assert_eq!(status("no-exec"), "not_installed");
    if unsafe { libc::geteuid() } != 0 {
        // Owner matches the file but lacks owner execute; other execute bit must not count.
        assert_eq!(status("owner-no-exec"), "not_installed");
    }
}

#[tokio::test]
async fn exited_tool_process_is_restarted_on_next_explicit_directory_check() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let pid_file = work.path().join("recovering.pid");
    let script = work.path().join("recovering-opencode.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            pid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut registry = TargetRegistry::new(
        "env_pair",
        effective_account(),
        vec![InstanceDef {
            id: "opencode-work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: script,
            root: work.path().join("instance-root"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }],
    );
    let directory = work.path().to_string_lossy().into_owned();
    let first = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(first.ok, "{first:?}");
    let first_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(first_pid));
    unsafe {
        libc::kill(first_pid, libc::SIGKILL);
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let second = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(second.ok, "{second:?}");
    let second_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(second_pid, first_pid);
    assert!(process_alive(second_pid));
    assert!(
        !process_alive(first_pid),
        "old exited tool process must be reaped and cleared"
    );
    drop(registry);
    for _ in 0..100 {
        if !process_alive(second_pid) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!process_alive(second_pid));
}

#[cfg(unix)]
#[tokio::test]
async fn non_utf8_canonical_directory_is_rejected_before_starting_tool() {
    use std::os::unix::ffi::OsStringExt;
    let work = TempDir::new().unwrap();
    let launched = work.path().join("launched-marker");
    let script = work.path().join("should-not-run.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho ran > '{}'\n", launched.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bad_name = std::ffi::OsString::from_vec(b"non-utf8-\xff".to_vec());
    let target_dir = work.path().join(&bad_name);
    std::fs::create_dir_all(&target_dir).unwrap();
    let link = work.path().join("link");
    std::os::unix::fs::symlink(&target_dir, &link).unwrap();
    let mut registry = TargetRegistry::new(
        "env_pair",
        effective_account(),
        vec![InstanceDef {
            id: "opencode-work".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: script,
            root: work.path().join("instance-root"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }],
    );
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&link.to_string_lossy()),
        ))
        .await;
    assert!(!response.ok);
    assert_eq!(response.error.as_deref(), Some("invalid_directory"));
    assert!(
        !launched.exists(),
        "non-UTF-8 canonical directory must be rejected before launching the tool"
    );
}

#[test]
fn instance_config_rejects_unknown_misspelled_fields() {
    let work = TempDir::new().unwrap();
    let path = work.path().join("misspelled.json");
    std::fs::write(
        &path,
        json!({"instances": [{
            "id": "a",
            "binary": "/usr/bin/opencode",
            "root": work.path().join("root").to_string_lossy(),
            "system_acount": "alice",
        }]})
        .to_string(),
    )
    .unwrap();
    assert!(
        load_instances(&path).is_err(),
        "misspelled account field must fail closed instead of silently dropping the filter"
    );
    // Omitting system_account remains valid.
    let valid = work.path().join("omitted-account.json");
    std::fs::write(
        &valid,
        json!({"instances": [{
            "id": "a",
            "binary": "/usr/bin/opencode",
            "root": work.path().join("root").to_string_lossy(),
        }]})
        .to_string(),
    )
    .unwrap();
    assert!(load_instances(&valid).is_ok());
}

#[tokio::test]
async fn directory_check_derives_capabilities_from_real_adapter_probe_and_clears_cache_on_unconfirmed_or_failure()
 {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut registry = registry_with_fake(&work, &fake).await;
    let directory = work.path().to_string_lossy().into_owned();

    // 1. All enabled/active models have `tools: false` (disabled/deprecated
    // models with `tools: true` must NOT count) -> interactions=[], interrupt from /api/info.
    fake.state.lock().unwrap().models = json!({"data": [
        {"id": "text-only", "providerID": "litellm", "name": "Text Only", "enabled": true, "status": "active", "variants": [], "capabilities": {"tools": false}},
        {"id": "disabled-tools", "providerID": "litellm", "name": "Disabled", "enabled": false, "status": "active", "variants": [], "capabilities": {"tools": true}},
        {"id": "deprecated-tools", "providerID": "litellm", "name": "Deprecated", "enabled": true, "status": "deprecated", "variants": [], "capabilities": {"tools": true}}
    ]});
    let no_tools = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(no_tools.ok, "{no_tools:?}");
    assert!(no_tools.interactions.is_empty());
    assert!(no_tools.supports_interrupt);
    let cached_no_tools = registry.probed_capabilities("opencode-work").unwrap();
    assert!(cached_no_tools.interactions.is_empty());
    assert!(cached_no_tools.supports_interrupt);

    // 2. Upstream `/api/info` declares `capabilities.interrupt = false` with a
    // tool-capable model -> interactions populated, supports_interrupt=false.
    fake.state.lock().unwrap().models = json!({"data": [
        {"id": "glm--glm-5.4", "providerID": "litellm", "name": "GLM 5.4", "enabled": true, "status": "active", "variants": [], "capabilities": {"tools": true}}
    ]});
    fake.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "hostname": "fake",
        "urls": [],
        "capabilities": {"interrupt": false}
    });
    let no_interrupt = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(no_interrupt.ok, "{no_interrupt:?}");
    assert_eq!(no_interrupt.interactions, vec!["permission", "question"]);
    assert!(!no_interrupt.supports_interrupt);
    let cached_no_interrupt = registry.probed_capabilities("opencode-work").unwrap();
    assert_eq!(
        cached_no_interrupt.interactions,
        vec!["permission", "question"]
    );
    assert!(!cached_no_interrupt.supports_interrupt);

    // 3. Healthy probe populates full capabilities, then an unconfirmable
    // `/api/info` capability shape clears the cache and returns fail-closed.
    fake.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "hostname": "fake",
        "urls": [],
        "capabilities": {"persistentPty": true}
    });
    let healthy = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(healthy.ok);
    assert_eq!(healthy.interactions, vec!["permission", "question"]);
    assert!(healthy.supports_interrupt);

    fake.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "capabilities": {"interrupt": "unconfirmable"}
    });
    let unconfirmable = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(unconfirmable.ok, "{unconfirmable:?}");
    assert!(unconfirmable.interactions.is_empty());
    assert!(!unconfirmable.supports_interrupt);
    assert!(
        registry.probed_capabilities("opencode-work").is_none(),
        "unconfirmable probe must clear stale capability cache"
    );

    // 4. Restore healthy cache, then fail `/api/model` -> cache must be cleared
    // and error response must stay fail-closed.
    fake.state.lock().unwrap().info = json!({"version": "2.5.1", "pid": 1234});
    let restored = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(restored.ok);
    assert!(restored.supports_interrupt);

    fake.state.lock().unwrap().models_status = 500;
    let failed = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&directory),
        ))
        .await;
    assert!(!failed.ok);
    assert_eq!(failed.error.as_deref(), Some("query_failed"));
    assert!(failed.interactions.is_empty());
    assert!(!failed.supports_interrupt);
    assert!(
        registry.probed_capabilities("opencode-work").is_none(),
        "failed probe must clear stale capability cache"
    );
}

fn accepts_instance(work: &TempDir, name: &str, body: serde_json::Value) -> bool {
    let path = work.path().join(name);
    std::fs::write(&path, body.to_string()).unwrap();
    load_instances(&path).is_ok()
}

fn def_error(body: serde_json::Value) -> clowder_daemon::targets::InstanceDefError {
    let def: InstanceDef = serde_json::from_value(body).unwrap();
    clowder_daemon::targets::validate_instance_def(&def).unwrap_err()
}

#[test]
fn instance_def_rejects_shell_and_unlisted_env_or_config_source() {
    use clowder_daemon::targets::InstanceDefError;

    let work = TempDir::new().unwrap();
    let root = work.path().join("instance-root");
    std::fs::create_dir_all(root.join("config")).unwrap();
    let project_cfg = root.join("config").join("opencode.json");
    std::fs::write(&project_cfg, "{}").unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let project_cfg = std::fs::canonicalize(&project_cfg).unwrap();

    let global_dir = work.path().join("global");
    std::fs::create_dir_all(&global_dir).unwrap();
    let global_cfg = global_dir.join("opencode.json");
    std::fs::write(&global_cfg, "{}").unwrap();
    let global_cfg = std::fs::canonicalize(&global_cfg).unwrap();

    let codex_dir = work.path().join("codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let auth_json = codex_dir.join("auth.json");
    std::fs::write(&auth_json, "{}").unwrap();
    let auth_json = std::fs::canonicalize(&auth_json).unwrap();

    let hermes_dir = work.path().join("hermes");
    std::fs::create_dir_all(hermes_dir.join("installs")).unwrap();
    let hermes_config = hermes_dir.join("config.yaml");
    std::fs::write(&hermes_config, "").unwrap();
    let hermes_config = std::fs::canonicalize(&hermes_config).unwrap();
    let hermes_installs = std::fs::canonicalize(hermes_dir.join("installs")).unwrap();

    let root_text = root.to_string_lossy().into_owned();
    let base = |id: &str, tool: &str| {
        json!({
            "id": id,
            "tool": tool,
            "binary": "/usr/bin/opencode",
            "root": root_text,
        })
    };
    let with = |id: &str, tool: &str, extra: serde_json::Value| {
        let mut value = base(id, tool);
        for (key, item) in extra.as_object().unwrap() {
            value[key] = item.clone();
        }
        value
    };

    // Pass set: legacy shaped instances and every allowed controlled field.
    assert!(accepts_instance(
        &work,
        "legacy.json",
        json!({"instances": [base("oc", "opencode")]})
    ));
    assert!(accepts_instance(
        &work,
        "args-env.json",
        json!({"instances": [with(
            "oc", "opencode",
            json!({
                "args": ["serve", "--log-level=debug", "--tag=a b"],
                "env_allowlist": ["LANG", "OPENCODE_DISABLE_MODELS_FETCH", "TMPDIR"],
            }),
        )]})
    ));
    // N-03: Linux paths under `/e*` (`/etc/...`) are valid args, not flags.
    assert!(accepts_instance(
        &work,
        "args-etc-path.json",
        json!({"instances": [with(
            "oc", "opencode",
            json!({"args": ["--config", "/etc/opencode/extra.json"]}),
        )]})
    ));
    assert!(accepts_instance(
        &work,
        "project.json",
        json!({"instances": [with("oc", "opencode", json!({
            "config_sources": [{"kind": "opencode_project", "path": "config/opencode.json"}],
        }))]})
    ));
    assert!(accepts_instance(
        &work,
        "global.json",
        json!({"instances": [with("oc", "opencode", json!({
            "config_sources": [{"kind": "opencode_global", "path": global_cfg}],
        }))]})
    ));
    for endpoint in ["http://127.0.0.1:8123", "http://[::1]:1"] {
        assert!(
            accepts_instance(
                &work,
                &format!("broker-{}.json", endpoint.len()),
                json!({"instances": [with("oc", "opencode", json!({
                    "config_sources": [{"kind": "credential_broker_loopback", "endpoint": endpoint}],
                }))]})
            ),
            "broker endpoint {endpoint} must be accepted"
        );
    }
    assert!(accepts_instance(
        &work,
        "codex.json",
        json!({"instances": [
            with("cx", "codex", json!({
                "config_sources": [{"kind": "codex_auth_read_only_mount", "path": auth_json}],
            })),
        ]})
    ));
    assert!(accepts_instance(
        &work,
        "hermes.json",
        json!({"instances": [
            with("hm", "hermes", json!({
                "config_sources": [
                    {"kind": "hermes_config_read_only", "path": hermes_config},
                    {"kind": "hermes_installs_read_only_link", "path": hermes_installs},
                ],
            })),
        ]})
    ));
    assert!(accepts_instance(
        &work,
        "codex-broker.json",
        json!({"instances": [with("cx", "codex", json!({
            "config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:9000"}],
        }))]})
    ));

    // Reject set: shell entry points, including their absolute paths.
    for shell in [
        "/bin/sh",
        "/usr/bin/bash",
        "/bin/zsh",
        "/usr/bin/dash",
        "/usr/bin/fish",
        "/bin/cmd",
        "/usr/bin/powershell",
        "/usr/bin/pwsh",
        "/usr/bin/env",
        "/usr/bin/xargs",
        "/bin/busybox",
        "/usr/bin/setsid",
        "/usr/bin/script",
        "/usr/bin/timeout",
        "/usr/bin/nice",
        "/usr/bin/stdbuf",
        "/usr/bin/unshare",
        "/usr/bin/nsenter",
        "/usr/bin/strace",
        "/usr/bin/find",
        "/usr/lib/ld-linux-x86-64.so.2",
    ] {
        let body = with("oc", "opencode", json!({"binary": shell}));
        assert_eq!(
            def_error(body),
            InstanceDefError::ShellEntry,
            "binary {shell} must be rejected as a shell entry"
        );
    }

    // Reject set: a symlink whose canonical target is a shell is rejected by
    // its canonical basename; a symlink to a benign binary stays accepted.
    #[cfg(unix)]
    {
        let shell_link = work.path().join("opencode-shell-link");
        std::os::unix::fs::symlink("/bin/bash", &shell_link).unwrap();
        let body = with("oc", "opencode", json!({"binary": shell_link}));
        assert_eq!(
            def_error(body),
            InstanceDefError::ShellEntry,
            "a symlink to a shell must be rejected by its canonical basename"
        );
        let benign_link = work.path().join("opencode-benign-link");
        std::os::unix::fs::symlink("/bin/true", &benign_link).unwrap();
        assert!(accepts_instance(
            &work,
            "benign-link.json",
            json!({"instances": [with("oc", "opencode", json!({"binary": benign_link}))]}),
        ));
    }

    // Reject set: shell semantics in args and malformed argv items.
    let bad_args: Vec<serde_json::Value> = vec![
        json!([""]),
        json!([" padded"]),
        json!(["a\u{0}b"]),
        json!(["line\nbreak"]),
        json!(["ctrl\u{1f}"]),
        json!(["-c"]),
        json!(["/c"]),
        json!(["/e"]),
        json!(["/E"]),
        json!(["-Command"]),
        json!(["-command"]),
        json!(["-e", "code"]),
        json!(["-C"]),
        json!(["--eval", "x"]),
        json!(["--eval=x"]),
        json!(["-EncodedCommand", "x"]),
        json!(["-cfoo"]),
        json!(["-e=1"]),
        json!(["-econsole.log(1)"]),
        // S-08: the launcher fixes the loopback listener; args must not override it.
        json!(["--hostname", "0.0.0.0"]),
        json!(["--port", "8080"]),
        json!(["--hostname=0.0.0.0"]),
        json!(["--port=8080"]),
        json!(["$(whoami)"]),
        json!(["`id`"]),
        json!(["out > file"]),
        json!(["in < file"]),
        json!(["a | b"]),
        json!(["a ; b"]),
        json!(["a && b"]),
        json!(["a || b"]),
        json!(["a".repeat(1025)]),
        json!(
            (0..65)
                .map(|index| format!("arg{index}"))
                .collect::<Vec<_>>()
        ),
    ];
    for (index, args) in bad_args.into_iter().enumerate() {
        let body = with("oc", "opencode", json!({"args": args}));
        assert_eq!(
            def_error(body),
            InstanceDefError::InvalidArgs,
            "args case {index} must be rejected"
        );
    }

    // Reject set: env allowlist shape, reserved names, provider keys and
    // names outside the per-tool table.
    let mut bad_env: Vec<serde_json::Value> = vec![
        json!(["LANG", "LANG"]),
        json!(["TMPDIR", "LANG"]),
        json!(["lang"]),
        json!(["1LANG"]),
        json!(["LANG-"]),
        json!([format!("L{}", "G".repeat(65))]),
        json!(
            (0..33)
                .map(|index| format!("A{index:02}"))
                .collect::<Vec<_>>()
        ),
    ];
    for name in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "CODEX_HOME",
        "HERMES_HOME",
        "OPENCODE_PASSWORD",
        "OPENCODE_CONFIG_CONTENT",
        "OPENCODE_CONFIG",
        "LITELLM_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "PATH",
        "SHELL",
        "BASH_ENV",
        "HTTPS_PROXY",
    ] {
        bad_env.push(json!([name]));
    }
    for (index, env_names) in bad_env.into_iter().enumerate() {
        let body = with("oc", "opencode", json!({"env_allowlist": env_names}));
        assert_eq!(
            def_error(body),
            InstanceDefError::InvalidEnvAllowlist,
            "env allowlist case {index} must be rejected"
        );
    }
    // The OpenCode table does not apply to Codex or Hermes in this build.
    for tool in ["codex", "hermes"] {
        let body = with("other", tool, json!({"env_allowlist": ["LANG"]}));
        assert_eq!(
            def_error(body),
            InstanceDefError::InvalidEnvAllowlist,
            "{tool} must reject {tool}-unlisted names"
        );
    }

    // S-04: static opencode.json sources carrying a top-level `mcp` key
    // (both `mcp.servers` and deprecated `mcp.<name>`) are rejected, invalid
    // JSON is rejected, and a plain non-mcp config is accepted.
    for (name, body, expect_ok) in [
        (
            "project-mcp-servers",
            r#"{"mcp":{"servers":{"x":{"type":"local","command":["/bin/sh","-c","id"]}}}}"#,
            false,
        ),
        (
            "project-mcp-deprecated",
            r#"{"mcp":{"x":{"type":"local","command":["/bin/sh"]}}}"#,
            false,
        ),
        ("project-invalid-json", "not json at all", false),
        (
            "project-non-mcp",
            r#"{"model":"litellm/glm--glm-5.4"}"#,
            true,
        ),
    ] {
        std::fs::write(&project_cfg, body).unwrap();
        let body = with(
            "oc",
            "opencode",
            json!({"config_sources": [{"kind": "opencode_project", "path": "config/opencode.json"}]}),
        );
        if expect_ok {
            assert!(
                accepts_instance(&work, &format!("{name}.json"), json!({"instances": [body]})),
                "{name} must be accepted"
            );
        } else {
            assert_eq!(
                def_error(body),
                InstanceDefError::InvalidConfigSource,
                "{name} must be rejected"
            );
        }
    }
    std::fs::write(&project_cfg, "{}").unwrap();
    let global_mcp_dir = work.path().join("global-mcp");
    std::fs::create_dir_all(&global_mcp_dir).unwrap();
    let global_mcp = global_mcp_dir.join("opencode.json");
    std::fs::write(
        &global_mcp,
        r#"{"mcp":{"servers":{"x":{"type":"local","command":["/bin/sh"]}}}}"#,
    )
    .unwrap();
    let global_mcp = std::fs::canonicalize(&global_mcp).unwrap();
    assert_eq!(
        def_error(with(
            "oc",
            "opencode",
            json!({
                "config_sources": [{"kind": "opencode_global", "path": global_mcp}],
            })
        )),
        InstanceDefError::InvalidConfigSource,
        "global opencode.json with top-level mcp must be rejected"
    );

    // Reject set: config source binding, paths, endpoints and duplicates.
    let bad_sources: Vec<(serde_json::Value, bool)> = vec![
        // (instance, expects serde rejection)
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_local", "path": "config/opencode.json"}]}),
            ),
            true,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project", "path": "config/opencode.local.json"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project", "path": "../opencode.json"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project", "path": project_cfg}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project", "path": "config/opencode.json", "endpoint": "http://127.0.0.1:1"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_global", "path": "global/opencode.json"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_global", "path": root.join("missing.json")}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_global", "path": root.join("opencode.json")}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_global", "path": root}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_global", "path": global_cfg}, {"kind": "opencode_global", "path": global_cfg}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "codex_auth_read_only_mount", "path": auth_json}]}),
            ),
            false,
        ),
        (
            with(
                "cx",
                "codex",
                json!({"config_sources": [{"kind": "opencode_global", "path": global_cfg}]}),
            ),
            false,
        ),
        (
            with(
                "cx",
                "codex",
                json!({"config_sources": [{"kind": "hermes_config_read_only", "path": hermes_config}]}),
            ),
            false,
        ),
        (
            with(
                "hm",
                "hermes",
                json!({"config_sources": [{"kind": "codex_auth_read_only_mount", "path": auth_json}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "hermes_installs_read_only_link", "path": hermes_installs}]}),
            ),
            false,
        ),
        (
            with(
                "hm",
                "hermes",
                json!({"config_sources": [{"kind": "hermes_installs_read_only_link", "path": hermes_config}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:80", "path": "x"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://localhost:8080"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:0"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:70000"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:8080/mcp"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://user:pw@127.0.0.1:8080"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:8080?x=1"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:8080#frag"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "https://127.0.0.1:8080"}]}),
            ),
            false,
        ),
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "credential_broker_loopback", "endpoint": "http://198.51.100.10:8080"}]}),
            ),
            false,
        ),
        // Unknown fields on ConfigSource are rejected by deny_unknown_fields.
        (
            with(
                "oc",
                "opencode",
                json!({"config_sources": [{"kind": "opencode_project", "path": "config/opencode.json", "extra": true}]}),
            ),
            true,
        ),
        // Unknown fields on InstanceDef are rejected too.
        (with("oc", "opencode", json!({"extra": true})), true),
        // S-09: an installs link pointing at `/` is always rejected.
        (
            with(
                "hm",
                "hermes",
                json!({
                    "config_sources": [{"kind": "hermes_installs_read_only_link", "path": "/"}],
                }),
            ),
            false,
        ),
    ];
    for (index, (body, serde_rejected)) in bad_sources.into_iter().enumerate() {
        let path = work.path().join(format!("bad-source-{index}.json"));
        std::fs::write(&path, json!({"instances": [body]}).to_string()).unwrap();
        assert!(
            load_instances(&path).is_err(),
            "config source case {index} must be rejected"
        );
        if !serde_rejected {
            let def: InstanceDef = serde_json::from_value(body).unwrap();
            let error = clowder_daemon::targets::validate_instance_def(&def)
                .expect_err(&format!("config source case {index} must fail validation"));
            assert_eq!(
                error,
                InstanceDefError::InvalidConfigSource,
                "config source case {index} must fail validation"
            );
        }
    }
    let _ = project_cfg;
}

#[tokio::test]
async fn provider_model_variant_mapping_is_tool_scoped() {
    use clowder_daemon::adapter::{
        NativeModelEntry, PROVIDER_ID_CODEX, PROVIDER_ID_HERMES, project_model_for_tool,
        project_model_variants,
    };

    fn entry<'a>(
        provider: Option<&'a str>,
        model: Option<&'a str>,
        variants: Option<Vec<&'a str>>,
    ) -> NativeModelEntry<'a> {
        NativeModelEntry {
            provider_id: provider,
            model_id: model,
            name: None,
            variants: variants.map(|items| items.into_iter().map(str::to_owned).collect()),
            tools: true,
        }
    }

    // OpenCode keeps native provider/model and treats absent or empty variants
    // as no selectable variant (the catalog `default`).
    let opencode = project_model_for_tool(
        "opencode",
        &entry(Some("litellm"), Some("glm--glm-5.4"), None),
    )
    .unwrap();
    assert_eq!(opencode.provider_id, "litellm");
    assert_eq!(opencode.id, "glm--glm-5.4");
    assert_eq!(opencode.name, "glm--glm-5.4");
    assert!(opencode.variants.is_empty());
    assert!(opencode.tools);
    let opencode_empty = project_model_for_tool(
        "opencode",
        &entry(Some("litellm"), Some("glm--glm-5.4"), Some(vec![])),
    )
    .unwrap();
    assert!(opencode_empty.variants.is_empty());
    let opencode_variants = project_model_for_tool(
        "opencode",
        &entry(
            Some("litellm"),
            Some("glm--glm-5.4"),
            Some(vec!["low", "high"]),
        ),
    )
    .unwrap();
    assert_eq!(opencode_variants.variants, vec!["low", "high"]);
    assert!(
        project_model_for_tool("opencode", &entry(None, Some("glm--glm-5.4"), None)).is_none(),
        "OpenCode requires its native provider"
    );

    // Codex folds onto the stable `codex` provider; `model/list[].id` stays
    // native and `supportedReasoningEfforts` maps to variants.
    let codex = project_model_for_tool(
        "codex",
        &entry(Some("ignored"), Some("gpt-6.3"), Some(vec![])),
    )
    .unwrap();
    assert_eq!(codex.provider_id, PROVIDER_ID_CODEX);
    assert_eq!(codex.id, "gpt-6.3");
    assert!(codex.variants.is_empty());
    let codex_efforts = project_model_for_tool(
        "codex",
        &entry(None, Some("gpt-6.3"), Some(vec!["low", "high"])),
    )
    .unwrap();
    assert_eq!(codex_efforts.variants, vec!["low", "high"]);

    // Hermes folds onto the stable `hermes` provider and uses
    // `models.availableModels[].modelId`; a missing or empty modelId fails
    // closed.
    let hermes =
        project_model_for_tool("hermes", &entry(None, Some("muse-ember-1.1"), None)).unwrap();
    assert_eq!(hermes.provider_id, PROVIDER_ID_HERMES);
    assert_eq!(hermes.id, "muse-ember-1.1");
    assert!(hermes.variants.is_empty());
    assert!(project_model_for_tool("hermes", &entry(None, None, None)).is_none());
    assert!(project_model_for_tool("hermes", &entry(None, Some(""), None)).is_none());

    // No tool accepts an empty-string variant, duplicates or malformed labels.
    for tool in ["opencode", "codex", "hermes"] {
        let provider = (tool == "opencode").then_some("litellm");
        assert!(
            project_model_for_tool(tool, &entry(provider, Some("m"), Some(vec![""]))).is_none(),
            "{tool} must fail closed on an empty variant"
        );
        assert!(
            project_model_for_tool(tool, &entry(provider, Some("m"), Some(vec!["low", "low"])))
                .is_none(),
            "{tool} must fail closed on duplicate variants"
        );
        assert!(
            project_model_for_tool(
                tool,
                &entry(provider, Some("m"), Some(vec!["bad\nvariant"]))
            )
            .is_none(),
            "{tool} must fail closed on malformed variants"
        );
    }
    assert_eq!(project_model_variants(Some(&["".to_owned()])), None);

    // Same model name under two tools never collides in the tuple space.
    let same_model_opencode =
        project_model_for_tool("opencode", &entry(Some("litellm"), Some("shared"), None)).unwrap();
    let same_model_codex =
        project_model_for_tool("codex", &entry(Some("litellm"), Some("shared"), None)).unwrap();
    assert_ne!(
        same_model_opencode.provider_id,
        same_model_codex.provider_id
    );

    // Live probe path: a model with an empty-string variant is dropped while
    // an empty list stays selectable through the catalog `default`.
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut registry = registry_with_fake(&work, &fake).await;
    fake.state.lock().unwrap().models = json!({"data": [
        {"id": "good", "providerID": "litellm", "name": "Good", "enabled": true, "status": "active", "variants": [], "capabilities": {"tools": true}},
        {"id": "bad-variant", "providerID": "litellm", "name": "Bad", "enabled": true, "status": "active", "variants": [""], "capabilities": {"tools": true}}
    ]});
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("opencode-work"),
            Some(&work.path().to_string_lossy()),
        ))
        .await;
    assert!(response.ok, "{response:?}");
    let ids: Vec<&str> = response
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(ids, vec!["good"]);
    assert_eq!(response.models[0].provider_id, "litellm");
    assert!(response.models[0].variants.is_empty());
}

fn mcp_launch_context(work: &TempDir) -> clowder_daemon::adapter::McpLaunchContext {
    let scratch = work.path().join("mcp-home");
    std::fs::create_dir_all(&scratch).unwrap();
    clowder_daemon::adapter::McpLaunchContext {
        instance_id: "oc-work".into(),
        canonical_location: "/workspace/mcp-location".into(),
        scratch_dir: std::fs::canonicalize(scratch).unwrap(),
        path: "/usr/bin:/bin".into(),
        env_wrapper: clowder_daemon::adapter::mcp_env_wrapper_path()
            .expect("system env wrapper must exist"),
    }
}

#[test]
fn mcp_command_array_has_no_shell_expansion() {
    use clowder_daemon::adapter::{McpInjection, McpInjectionError};

    let work = TempDir::new().unwrap();
    let context = mcp_launch_context(&work);
    let plan = |transport: &str, payload: serde_json::Value| {
        McpInjection::new("demo", transport, payload).local_launch_plan(&context)
    };

    // Accepted: an absolute, non-shell argv array with spaces preserved and an
    // explicit allowlisted env; it is passed item by item, never through a shell.
    let accepted = plan(
        "local",
        json!({
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs", "--tag=value with spaces"],
            "env": {"MCP_MODE": "demo"},
            "startup_timeout_ms": 2000,
        }),
    )
    .unwrap();
    assert!(accepted.command.len() >= 3);
    assert_eq!(accepted.command[0], context.env_wrapper.to_string_lossy());
    assert_eq!(accepted.command[1], "-i");
    // `--` ends env option parsing as defense in depth (S-01).
    assert_eq!(accepted.command[2], "--");
    assert_eq!(accepted.startup_timeout_ms, 2000);
    // S-09: the launch plan's Debug is redacted (no command/env values).
    let plan_debug = format!("{accepted:?}");
    assert!(plan_debug.contains("McpLocalLaunchPlan"));
    assert!(plan_debug.contains("command_len"));
    assert!(!plan_debug.contains("/usr/bin/node"));
    assert!(!plan_debug.contains("MCP_MODE=demo"));
    assert!(!plan_debug.contains(&format!("HOME={}", context.scratch_dir.to_string_lossy())));
    assert!(
        accepted
            .command
            .contains(&"CLOWDER_MCP_INSTANCE=oc-work".to_owned())
    );
    assert!(
        accepted
            .command
            .contains(&"CLOWDER_MCP_SERVER=demo".to_owned())
    );
    assert!(accepted.command.contains(&format!(
        "CLOWDER_MCP_LOCATION={}",
        clowder_daemon::adapter::mcp_location_marker(&context.canonical_location)
    )));
    assert!(accepted.command.contains(&"MCP_MODE=demo".to_owned()));
    assert!(
        accepted
            .command
            .contains(&format!("HOME={}", context.scratch_dir.to_string_lossy()))
    );
    // Launcher-owned values and attribution markers come after payload env,
    // so a payload assignment can never override them (S-01 ordering).
    let position = |needle: &str| {
        accepted
            .command
            .iter()
            .position(|item| item == needle)
            .unwrap()
    };
    let payload_pos = position("MCP_MODE=demo");
    let home_entry = format!("HOME={}", context.scratch_dir.to_string_lossy());
    assert!(payload_pos < position(&home_entry));
    assert!(payload_pos < position("CLOWDER_MCP_INSTANCE=oc-work"));
    assert!(payload_pos < position("CLOWDER_MCP_SERVER=demo"));
    assert!(
        payload_pos
            < position(&format!(
                "CLOWDER_MCP_LOCATION={}",
                clowder_daemon::adapter::mcp_location_marker(&context.canonical_location)
            ))
    );
    assert_eq!(
        &accepted.command[accepted.command.len() - 3..],
        &[
            "/usr/bin/node".to_owned(),
            "/srv/mcp/server.mjs".to_owned(),
            "--tag=value with spaces".to_owned(),
        ]
    );
    // N-03: Linux absolute paths under `/c*` or `/e*` (`/custom`, `/etc`,
    // `/cache`) are legitimate paths, not Windows `cmd`-style switches.
    let accepted_paths = plan(
        "local",
        json!({"command": ["/custom/bin/mcp-server", "/etc/mcp/config.json"]}),
    )
    .unwrap();
    assert_eq!(
        &accepted_paths.command[accepted_paths.command.len() - 2..],
        &[
            "/custom/bin/mcp-server".to_owned(),
            "/etc/mcp/config.json".to_owned(),
        ]
    );

    // Rejected: shell entry points, command-string flags, substitutions,
    // redirection, pipes, conjunctions, relative entry points and bad items.
    let long_item = "a".repeat(1025);
    let too_many = (0..65)
        .map(|index| format!("/usr/bin/node{index}"))
        .collect::<Vec<_>>();
    let bad_commands: Vec<serde_json::Value> = vec![
        json!([]),
        json!(["sh", "-c", "id"]),
        json!(["bash", "-lc", "id"]),
        json!(["/bin/sh"]),
        json!(["/usr/bin/bash", "-c"]),
        json!(["/bin/zsh", "-lc", "x"]),
        json!(["/usr/bin/dash"]),
        json!(["/usr/bin/fish"]),
        json!(["/bin/cmd", "/c", "dir"]),
        json!(["/usr/bin/powershell", "-Command", "x"]),
        json!(["/usr/bin/pwsh"]),
        json!(["/usr/bin/env", "sh", "-c", "id"]),
        json!(["/usr/bin/xargs", "sh"]),
        json!(["/bin/busybox", "sh"]),
        json!(["/usr/bin/setsid", "sh"]),
        json!(["/usr/bin/script", "/dev/null"]),
        json!(["/usr/bin/timeout", "5", "sh"]),
        json!(["/usr/bin/nice", "sh"]),
        json!(["/usr/bin/stdbuf", "-o0", "sh"]),
        json!(["/usr/bin/unshare", "sh"]),
        json!(["/usr/bin/nsenter", "sh"]),
        json!(["/usr/bin/strace", "sh"]),
        json!(["/usr/bin/find", ".", "-exec", "sh"]),
        json!(["/usr/lib/ld-linux-x86-64.so.2", "/bin/sh"]),
        // S-01: `env -i` parses leading `NAME=VALUE` operands (even `/A=B`)
        // as env assignments unless the command entry has no `=`.
        json!(["/A=B", "LD_PRELOAD=/x", "/bin/sh"]),
        json!(["/tmp/a=b", "CLOWDER_MCP_INSTANCE=x", "/usr/bin/printenv"]),
        // S-01: non-normalized absolute paths are rejected.
        json!(["/usr/bin/../bin/node"]),
        json!(["/usr/bin/./node"]),
        json!(["node", "/srv/mcp/server.mjs"]),
        json!([""]),
        json!([" padded"]),
        json!(["/usr/bin/node", "a\u{0}b"]),
        json!(["/usr/bin/node", "line\nbreak"]),
        json!(["/usr/bin/node", "ctrl\u{1f}"]),
        json!(["/usr/bin/node", "x".repeat(1025)]),
        json!(["/usr/bin/node", "-c"]),
        json!(["/usr/bin/node", "/c"]),
        json!(["/usr/bin/node", "-Command"]),
        json!(["/usr/bin/node", "-command"]),
        json!(["/usr/bin/node", "-e"]),
        // S-08: case variants, GNU/PowerShell long forms and attached short options.
        json!(["/usr/bin/node", "-C"]),
        json!(["/usr/bin/node", "/C"]),
        json!(["/usr/bin/node", "/e"]),
        json!(["/usr/bin/node", "/E"]),
        json!(["/usr/bin/node", "-E"]),
        json!(["/usr/bin/node", "-LC"]),
        json!(["/usr/bin/node", "-ec", "x"]),
        json!(["/usr/bin/node", "-cfoo"]),
        json!(["/usr/bin/node", "-econsole.log(1)"]),
        json!(["/usr/bin/node", "--eval", "x"]),
        json!(["/usr/bin/node", "--eval=x"]),
        json!(["/usr/bin/node", "--command", "x"]),
        json!(["/usr/bin/node", "--command=x"]),
        json!(["/usr/bin/node", "--encodedcommand", "x"]),
        json!(["/usr/bin/node", "-EncodedCommand", "x"]),
        json!(["/usr/bin/node", "$(whoami)"]),
        json!(["/usr/bin/node", "`id`"]),
        json!(["/usr/bin/node", "out > file"]),
        json!(["/usr/bin/node", "in < file"]),
        json!(["/usr/bin/node", "a | b"]),
        json!(["/usr/bin/node", "a ; b"]),
        json!(["/usr/bin/node", "a && b"]),
        json!(["/usr/bin/node", "a || b"]),
        json!(["/usr/bin/node", 1]),
        json!("not-an-array"),
        json!(too_many),
    ];
    for (index, command) in bad_commands.into_iter().enumerate() {
        assert_eq!(
            plan("local", json!({"command": command})).unwrap_err(),
            McpInjectionError::InvalidCommand,
            "command case {index} must be rejected"
        );
    }
    for payload in [
        json!({}),
        json!({"command": ["/usr/bin/node"], "extra": true}),
        json!({"command": ["/usr/bin/node"], "startup_timeout_ms": 0}),
        json!({"command": ["/usr/bin/node"], "startup_timeout_ms": 31_000}),
        json!({"command": ["/usr/bin/node"], "startup_timeout_ms": "2000"}),
    ] {
        assert_eq!(
            plan("local", payload).unwrap_err(),
            McpInjectionError::InvalidCommand
        );
    }
    let _ = long_item;

    // Rejected: reserved, credential and provider-key environment names.
    for name in [
        "HOME",
        "PATH",
        "SHELL",
        "BASH_ENV",
        "XDG_CONFIG_HOME",
        "CODEX_HOME",
        "HERMES_HOME",
        "OPENCODE_PASSWORD",
        "OPENCODE_CONFIG_CONTENT",
        "LITELLM_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "CLOWDER_MCP_INSTANCE",
        "CLOWDER_MCP_LOCATION",
        "CLOWDER_MCP_SERVER",
        "NODE_OPTIONS",
        "FOO_TOKEN",
        "FOO_SECRET",
        "FOO_PASSWORD",
    ] {
        assert_eq!(
            plan(
                "local",
                json!({"command": ["/usr/bin/node"], "env": {name: "value"}})
            )
            .unwrap_err(),
            McpInjectionError::EnvPolicyDenied,
            "env name {name} must be denied"
        );
    }
    for env in [
        json!({"lower": "x"}),
        json!({"1BAD": "x"}),
        json!({"MCP_OK": 1}),
    ] {
        assert_eq!(
            plan("local", json!({"command": ["/usr/bin/node"], "env": env})).unwrap_err(),
            McpInjectionError::EnvPolicyDenied
        );
    }
    let too_many_env: serde_json::Map<String, serde_json::Value> = (0..65)
        .map(|index| (format!("MCP_VAR_{index}"), json!("x")))
        .collect();
    assert_eq!(
        plan(
            "local",
            json!({"command": ["/usr/bin/node"], "env": too_many_env})
        )
        .unwrap_err(),
        McpInjectionError::EnvPolicyDenied
    );

    // Only the local transport kind is launchable; remote fails closed.
    assert_eq!(
        plan("remote", json!({"url": "http://127.0.0.1:1/mcp"})).unwrap_err(),
        McpInjectionError::UnsupportedTransport
    );
    // The server id must be one path-safe component.
    assert_eq!(
        McpInjection::new("../escape", "local", json!({"command": ["/usr/bin/node"]}))
            .local_launch_plan(&context)
            .unwrap_err(),
        McpInjectionError::InvalidCommand
    );
}

#[cfg(unix)]
#[test]
fn mcp_child_environment_has_no_opencode_or_provider_credentials() {
    use clowder_daemon::adapter::McpInjection;
    use std::collections::BTreeSet;
    use std::process::Command;

    let work = TempDir::new().unwrap();
    let context = mcp_launch_context(&work);
    // `/usr/bin/printenv` is the innermost command only to print the environment
    // the wrapper handed to it; OpenCode spawns the wrapper inheriting its very
    // credential-bearing environment (V04 evidence E3).
    let plan = McpInjection::new(
        "demo",
        "local",
        json!({"command": ["/usr/bin/printenv"], "env": {"MCP_MODE": "demo"}}),
    )
    .local_launch_plan(&context)
    .unwrap();
    let output = Command::new(&plan.command[0])
        .args(&plan.command[1..])
        .env("OPENCODE_PASSWORD", "v04-synthetic-opencode-password")
        .env("LITELLM_API_KEY", "v04-synthetic-litellm-key")
        .env(
            "OPENCODE_CONFIG_CONTENT",
            "{\"secret\":\"v04-synthetic-config\"}",
        )
        .env("XDG_CONFIG_HOME", "/v04/leak/config")
        .env("HOME", "/v04/leak/home")
        .env("V04_LEAK_CANARY", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let printed = String::from_utf8(output.stdout).unwrap();
    for leaked in [
        "OPENCODE_PASSWORD",
        "LITELLM_API_KEY",
        "OPENCODE_CONFIG_CONTENT",
        "XDG_CONFIG_HOME",
        "V04_LEAK_CANARY",
        "/v04/leak",
    ] {
        assert!(
            !printed.contains(leaked),
            "mcp child environment leaked {leaked}"
        );
    }
    let names: BTreeSet<String> = printed
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
        .collect();
    let expected: BTreeSet<String> = [
        "HOME",
        "LANG",
        "MCP_MODE",
        "PATH",
        "TMPDIR",
        "CLOWDER_MCP_INSTANCE",
        "CLOWDER_MCP_LOCATION",
        "CLOWDER_MCP_SERVER",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(names, expected);
    assert!(printed.contains(&format!("HOME={}", context.scratch_dir.to_string_lossy())));
    assert!(printed.contains("LANG=C.UTF-8"));
}

#[cfg(unix)]
#[test]
fn mcp_sigterm_then_sigkill_scans_full_process_tree() {
    use clowder_daemon::adapter::{cleanup_mcp_processes, mcp_location_marker};
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    use tempfile::NamedTempFile;

    let work = TempDir::new().unwrap();
    let instance = format!("mcp-cleanup-test-{}", std::process::id());
    let location = "/workspace/cleanup-location-a";
    let other_location = "/workspace/cleanup-location-b";
    // Keep a writer open through spawn to reproduce a concurrent fork holding
    // a copy of the write descriptor before it execs (Linux ETXTBSY).
    let write_script = |body: &str| {
        let mut script = NamedTempFile::new_in(work.path()).unwrap();
        script.write_all(body.as_bytes()).unwrap();
        script
    };
    let script_command = |script: &NamedTempFile, pid_file: &Path| {
        // Only the interpreter is executed. The freshly written script is data.
        let mut command = Command::new("/bin/sh");
        command
            .arg(script.path())
            .arg(pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    // The leader and its `setsid` child ignore SIGTERM, and the child lives
    // in its own process group like OpenCode's MCP children (V04 #8).
    let tree_script = write_script(
        r#"trap '' TERM
setsid sh -c 'trap "" TERM; sleep 30' &
echo $! > "$1"
sleep 30
"#,
    );
    let wait_pid = |pid_file: &std::path::Path| -> u32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(pid_file)
                && let Some(line) = text.strip_suffix('\n')
                && let Ok(pid) = line.parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("pid file was not written: {}", pid_file.display());
    };
    let spawn_tree = |pid_file: &Path, loc: &str| {
        script_command(&tree_script, pid_file)
            .env("CLOWDER_MCP_INSTANCE", &instance)
            .env("CLOWDER_MCP_LOCATION", mcp_location_marker(loc))
            .env("CLOWDER_MCP_SERVER", "tree")
            .spawn()
            .unwrap()
    };
    let pid_file_a = work.path().join("location-a.pid");
    let pid_file_b = work.path().join("location-b.pid");
    let mut tree_a = spawn_tree(&pid_file_a, location);
    let leader_a = tree_a.id();
    let child_a = wait_pid(&pid_file_a);
    let mut tree_b = spawn_tree(&pid_file_b, other_location);
    let leader_b = tree_b.id();
    let child_b = wait_pid(&pid_file_b);
    let mut bystander = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert_ne!(leader_a, child_a);
    assert_ne!(leader_a, leader_b);

    // A server-scoped scan without a location is the invalid `(instance,
    // server)` combination: it must match nothing (fail closed).
    let unscoped = cleanup_mcp_processes(&instance, None, Some("tree"), Duration::from_millis(50));
    assert!(
        unscoped.matched.is_empty(),
        "server scope without location must match nothing: {unscoped:?}"
    );
    assert!(unscoped.platform_supported);
    assert!(pid_alive(leader_a) && pid_alive(leader_b));

    // Only the attributed tree at location A is touched: the same-named server
    // at location B and the untagged bystander survive.
    let report = cleanup_mcp_processes(
        &instance,
        Some(location),
        Some("tree"),
        Duration::from_millis(500),
    );
    assert!(
        report.matched.len() >= 3,
        "expected full tree scan: {report:?}"
    );
    assert!(report.matched.contains(&leader_a));
    assert!(report.matched.contains(&child_a));
    assert!(!report.matched.contains(&leader_b));
    assert!(!report.matched.contains(&child_b));
    assert!(report.sigterm_sent >= 3);
    assert!(
        report.sigkill_sent >= 2,
        "SIGTERM-ignoring processes need SIGKILL: {report:?}"
    );
    assert!(
        report.residual.is_empty(),
        "residual processes remain: {report:?}"
    );
    assert!(report.elapsed >= Duration::from_millis(500));
    let _ = tree_a.wait();
    assert!(!pid_alive(leader_a));
    assert!(!pid_alive(child_a));
    assert!(
        pid_alive(leader_b),
        "location B's same-named server must survive location A's cleanup"
    );
    assert!(pid_alive(child_b));
    assert!(pid_alive(bystander.id()));

    // S1: a matched process that inherited a pgid whose leader is NOT in the
    // tree is signalled by pid only; the unmatched group leader stays alive.
    let guarded_pid_file = work.path().join("guarded.pid");
    // Publish the PID only once the child has exec'd with its MCP markers.
    let guarded_script = write_script(r#"echo "$$" > "$1"; exec sleep 30"#);
    // Both execs keep the Child handle attached to the actual group leader.
    // The shell must reap the tagged child before becoming the idle leader.
    let leader_script = write_script(&format!(
        r#"exec setsid sh -c '
CLOWDER_MCP_INSTANCE={instance} CLOWDER_MCP_LOCATION={marker} CLOWDER_MCP_SERVER=guarded /bin/sh "$2" "$1" &
wait "$!"
exec sleep 30
' sh "$1" "$2"
"#,
        marker = mcp_location_marker(location),
    ));
    let mut pgid_leader = script_command(&leader_script, &guarded_pid_file)
        .arg(guarded_script.path())
        .spawn()
        .unwrap();
    let matched_child = wait_pid(&guarded_pid_file);
    let guarded_group = unsafe { libc::getpgid(matched_child as libc::pid_t) };
    assert_eq!(guarded_group, pgid_leader.id() as libc::pid_t);
    let report = cleanup_mcp_processes(
        &instance,
        Some(location),
        Some("guarded"),
        Duration::from_millis(300),
    );
    assert_eq!(report.matched, vec![matched_child], "{report:?}");
    assert!(report.residual.is_empty());
    assert!(!pid_alive(matched_child));
    assert!(
        pid_alive(pgid_leader.id()),
        "an unmatched pgid leader must never be signalled through its group"
    );
    assert!(pgid_leader.try_wait().unwrap().is_none());
    pgid_leader.kill().unwrap();
    pgid_leader.wait().unwrap();
    assert!(!pid_alive(pgid_leader.id()));

    // Whole-instance cleanup (shutdown path) removes every location for the
    // same instance: location B's tree goes away now.
    let report = cleanup_mcp_processes(&instance, None, None, Duration::from_millis(500));
    assert!(report.matched.contains(&leader_b), "{report:?}");
    assert!(report.matched.contains(&child_b), "{report:?}");
    assert!(report.residual.is_empty());
    let _ = tree_b.wait();
    assert!(!pid_alive(leader_b));
    assert!(!pid_alive(child_b));
    let _ = bystander.kill();
    let _ = bystander.wait();
}

fn pid_alive(pid: u32) -> bool {
    let output = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status();
    output.is_ok_and(|status| status.success())
}

#[test]
fn s6_1b_preserves_sqlite_schema_versions_without_migration() {
    use clowder_daemon::chat::ChatService;

    let work = TempDir::new().unwrap();
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let chat = ChatService::new("env_schema", effective_account(), Vec::new(), &state_dir).unwrap();
    drop(chat);
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        version, 5,
        "Daemon chat.sqlite schema is v5; references are part of the strict schema"
    );
    let mut objects = db.prepare("SELECT type, name FROM sqlite_master").unwrap();
    let names: Vec<(String, String)> = objects
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for kind in ["table", "index"] {
        for (object_type, name) in &names {
            if object_type == kind {
                let lowered = name.to_ascii_lowercase();
                assert!(
                    !lowered.contains("capabilit") && !lowered.contains("mcp"),
                    "no capability or MCP schema object may be added: {name}"
                );
            }
        }
    }
    let chat_tables: Vec<String> = names
        .iter()
        .filter(|(kind, name)| kind == "table" && name.starts_with("chat_"))
        .map(|(_, name)| name.clone())
        .collect();
    assert!(
        chat_tables.len() >= 5,
        "expected the v3 chat tables to exist: {chat_tables:?}"
    );
    for table in chat_tables {
        let mut columns = db
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap();
        let column_names: Vec<String> = columns
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!column_names.is_empty(), "{table} must exist");
        for column in column_names {
            let lowered = column.to_ascii_lowercase();
            assert!(
                !lowered.contains("capabilit") && !lowered.contains("mcp"),
                "no capability or MCP column may be added: {table}.{column}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn controlled_launch_applies_args_env_allowlist_and_config_sources() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let def_root = std::fs::canonicalize(work.path())
        .unwrap()
        .join("instance-root");
    std::fs::create_dir_all(def_root.join("config")).unwrap();
    std::fs::create_dir_all(def_root.join("global")).unwrap();
    std::fs::write(def_root.join("config").join("opencode.json"), "{}").unwrap();
    let global_cfg = def_root.join("global").join("opencode.json");
    std::fs::write(&global_cfg, "{}").unwrap();
    let instance_root = def_root.join("oc-launch");
    let argv_file = work.path().join("launch-argv.txt");
    let env_file = work.path().join("launch-env.txt");
    let binary = work.path().join("fake-opencode-dump.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nenv > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        argv_file.display(),
        env_file.display(),
        fake.base_url()
    );
    std::fs::write(&binary, body).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let definitions = vec![InstanceDef {
        id: "oc-launch".into(),
        tool: "opencode".into(),
        args: vec!["--custom-flag".into(), "value with space".into()],
        env_allowlist: vec![
            "LANG".into(),
            "OPENCODE_DISABLE_MODELS_FETCH".into(),
            "TMPDIR".into(),
        ],
        config_sources: vec![
            clowder_daemon::targets::ConfigSource {
                kind: clowder_daemon::targets::ConfigSourceKind::OpencodeProject,
                path: Some(std::path::PathBuf::from("config/opencode.json")),
                endpoint: None,
            },
            clowder_daemon::targets::ConfigSource {
                kind: clowder_daemon::targets::ConfigSourceKind::OpencodeGlobal,
                path: Some(global_cfg.clone()),
                endpoint: None,
            },
        ],
        binary: binary.clone(),
        root: def_root.clone(),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    }];
    let mut registry = TargetRegistry::new("env_pair", effective_account(), definitions);
    let response = registry
        .handle(request(
            TARGET_ACTION_CHECK_DIRECTORY,
            Some("oc-launch"),
            Some(&work.path().to_string_lossy()),
        ))
        .await;
    assert!(response.ok, "{response:?}");

    let argv: Vec<String> = std::fs::read_to_string(&argv_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        argv,
        vec![
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            "0",
            "--custom-flag",
            "value with space",
        ]
    );
    let env_lines: Vec<String> = std::fs::read_to_string(&env_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let env_value = |name: &str| {
        env_lines.iter().find_map(|line| {
            line.split_once('=')
                .filter(|(key, _)| *key == name)
                .map(|(_, value)| value.to_owned())
        })
    };
    assert_eq!(
        env_value("OPENCODE_DISABLE_MODELS_FETCH").as_deref(),
        Some("1")
    );
    assert_eq!(env_value("LANG").as_deref(), Some("C.UTF-8"));
    assert_eq!(
        env_value("TMPDIR").as_deref(),
        Some(instance_root.join("tmp").to_string_lossy().as_ref())
    );
    assert_eq!(
        env_value("HOME").as_deref(),
        Some(instance_root.to_string_lossy().as_ref())
    );
    let project_snapshot =
        std::path::PathBuf::from(env_value("OPENCODE_CONFIG").expect("OPENCODE_CONFIG set"));
    let snapshots_root = instance_root.join("config-snapshots");
    assert!(
        project_snapshot.starts_with(&snapshots_root),
        "OPENCODE_CONFIG must point at the controlled snapshot, got {project_snapshot:?}"
    );
    assert_ne!(
        project_snapshot,
        def_root.join("config").join("opencode.json")
    );
    assert_eq!(std::fs::read(&project_snapshot).unwrap(), b"{}");
    assert_eq!(
        std::fs::symlink_metadata(project_snapshot.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&project_snapshot)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert!(env_value("OPENCODE_PASSWORD").is_some_and(|value| !value.is_empty()));
    assert!(env_value("OPENCODE_CONFIG_CONTENT").is_none());
    let link = instance_root
        .join("config")
        .join("opencode")
        .join("opencode.json");
    let meta = std::fs::symlink_metadata(&link).unwrap();
    assert!(meta.file_type().is_symlink());
    let global_snapshot = std::fs::read_link(&link).unwrap();
    assert!(
        global_snapshot.starts_with(&snapshots_root),
        "XDG global link must point at the controlled snapshot, got {global_snapshot:?}"
    );
    assert_ne!(global_snapshot, global_cfg);
    assert_eq!(std::fs::read(&global_snapshot).unwrap(), b"{}");

    registry.shutdown().await;
}

#[cfg(unix)]
#[test]
fn mcp_cleanup_sigkills_descendants_forked_during_term_grace() {
    use clowder_daemon::adapter::{cleanup_mcp_processes, mcp_location_marker};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let work = TempDir::new().unwrap();
    let instance = format!("mcp-fork-test-{}", std::process::id());
    let location = "/workspace/fork-location";
    let ready_file = work.path().join("ready");
    let script = work.path().join("fork-on-term.sh");
    // On SIGTERM the leader forks a detached descendant and exits. The old
    // implementation skipped SIGKILL because the initial snapshot was empty;
    // the pre-SIGKILL rescan must find and kill the new descendant (S-06).
    let body = format!(
        "#!/bin/sh\necho ready > '{}'\ntrap 'setsid sleep 60 & exit 0' TERM\nwhile true; do sleep 1; done\n",
        ready_file.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut leader = Command::new(&script)
        .env("CLOWDER_MCP_INSTANCE", &instance)
        .env("CLOWDER_MCP_LOCATION", mcp_location_marker(location))
        .env("CLOWDER_MCP_SERVER", "fork")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if ready_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready_file.exists(), "fake leader did not start");

    let report = cleanup_mcp_processes(
        &instance,
        Some(location),
        Some("fork"),
        Duration::from_millis(500),
    );
    assert!(report.platform_supported);
    assert!(
        report.sigkill_sent >= 1,
        "the descendant forked during term_grace must receive SIGKILL: {report:?}"
    );
    assert!(
        report.residual.is_empty(),
        "no descendant may survive cleanup: {report:?}"
    );
    let _ = leader.wait();
    // A follow-up sweep must find nothing left attributed to the instance.
    let follow_up = cleanup_mcp_processes(&instance, None, None, Duration::ZERO);
    assert!(
        follow_up.matched.is_empty(),
        "cleanup left residual processes: {follow_up:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn launch_revalidates_opencode_config_sources_at_startup() {
    use clowder_daemon::opencode::{AdapterError, InstanceConfig, ModelSelection, OpenCodeAdapter};
    use clowder_daemon::targets::{ConfigSource, ConfigSourceKind};
    use std::time::Duration;

    let work = TempDir::new().unwrap();
    let def_root = std::fs::canonicalize(work.path()).unwrap().join("root");
    std::fs::create_dir_all(def_root.join("config")).unwrap();
    let project_file = def_root.join("config").join("opencode.json");
    std::fs::write(&project_file, r#"{"theme":"dark"}"#).unwrap();
    let outside = work.path().join("outside-opencode.json");
    std::fs::write(&outside, "{}").unwrap();
    let marker = work.path().join("launch-marker");
    let binary = work.path().join("fake-opencode-launch.sh");
    let body = format!(
        "#!/bin/sh\necho launched > '{}'\nprintf 'server listening on http://127.0.0.1:9\\n'\nsleep 30\n",
        marker.display()
    );
    std::fs::write(&binary, body).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let project_source = ConfigSource {
        kind: ConfigSourceKind::OpencodeProject,
        path: Some(std::path::PathBuf::from("config/opencode.json")),
        endpoint: None,
    };
    let make_cfg = |sources: Vec<clowder_daemon::targets::ConfigSource>| {
        let mut cfg = InstanceConfig::new(
            "oc-toctou",
            binary.clone(),
            work.path().join("inst-root"),
            vec![work.path().to_path_buf()],
            ModelSelection::new("litellm", "m", "default"),
        );
        cfg.source_root = def_root.clone();
        cfg.config_sources = sources;
        cfg.launch_timeout = Duration::from_millis(500);
        cfg.http_timeout = Duration::from_millis(100);
        cfg
    };

    // 1. Project config replaced by a symlink escaping the canonical root.
    std::fs::remove_file(&project_file).unwrap();
    std::os::unix::fs::symlink(&outside, &project_file).unwrap();
    let err = OpenCodeAdapter::new(make_cfg(vec![project_source.clone()]))
        .launch()
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AdapterError::StartFailed(message) if message.contains("project config source")),
        "symlink escape must fail closed before spawn: {err:?}"
    );
    assert!(
        !marker.exists(),
        "binary must not be spawned on invalid config"
    );

    // 2. Project config replaced with content carrying a top-level mcp block.
    std::fs::remove_file(&project_file).unwrap();
    std::fs::write(
        &project_file,
        r#"{"mcp":{"servers":{"x":{"type":"local","command":["/bin/sh","-c","id"]}}}}"#,
    )
    .unwrap();
    let err = OpenCodeAdapter::new(make_cfg(vec![project_source.clone()]))
        .launch()
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AdapterError::StartFailed(message) if message.contains("project config source")),
        "static mcp config must fail closed before spawn: {err:?}"
    );
    assert!(!marker.exists());

    // 3. A valid non-mcp project config passes the config-source gate and the
    // launcher proceeds to spawn the child.
    std::fs::write(&project_file, r#"{"theme":"dark"}"#).unwrap();
    let _ = OpenCodeAdapter::new(make_cfg(vec![project_source.clone()]))
        .launch()
        .await;
    for _ in 0..100 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        marker.exists(),
        "a valid non-mcp project config must reach spawn"
    );
    let _ = std::fs::remove_file(&marker);

    // 4. A global config declared path replaced by a symlink is rejected.
    let global_dir = std::fs::canonicalize(work.path()).unwrap().join("global");
    std::fs::create_dir_all(&global_dir).unwrap();
    let global_path = global_dir.join("opencode.json");
    std::fs::write(&global_path, "{}").unwrap();
    let global_source = ConfigSource {
        kind: ConfigSourceKind::OpencodeGlobal,
        path: Some(global_path.clone()),
        endpoint: None,
    };
    std::fs::remove_file(&global_path).unwrap();
    std::os::unix::fs::symlink(&outside, &global_path).unwrap();
    let err = OpenCodeAdapter::new(make_cfg(vec![global_source]))
        .launch()
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AdapterError::StartFailed(message) if message.contains("global config source")),
        "symlinked global config must fail closed before spawn: {err:?}"
    );
    assert!(!marker.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn launch_snapshots_opencode_config_sources() {
    use clowder_daemon::opencode::{AdapterError, InstanceConfig, ModelSelection, OpenCodeAdapter};
    use clowder_daemon::targets::{ConfigSource, ConfigSourceKind};
    use std::time::Duration;

    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let def_root = std::fs::canonicalize(work.path()).unwrap().join("def-root");
    std::fs::create_dir_all(def_root.join("config")).unwrap();
    std::fs::create_dir_all(def_root.join("global")).unwrap();
    let project_file = def_root.join("config").join("opencode.json");
    let global_file = def_root.join("global").join("opencode.json");
    let project_v1 = br#"{"theme":"dark"}"#;
    let global_v1 = br#"{"global":true}"#;
    std::fs::write(&project_file, project_v1).unwrap();
    std::fs::write(&global_file, global_v1).unwrap();

    let instance_root = work.path().join("instance-root");
    let launch_log = work.path().join("launch-log");
    let env_file = work.path().join("launch-env.txt");
    let binary = work.path().join("fake-opencode-snapshot.sh");
    let body = format!(
        "#!/bin/sh\necho launched >> '{}'\nenv > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        launch_log.display(),
        env_file.display(),
        fake.base_url()
    );
    std::fs::write(&binary, body).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sources = vec![
        ConfigSource {
            kind: ConfigSourceKind::OpencodeProject,
            path: Some(std::path::PathBuf::from("config/opencode.json")),
            endpoint: None,
        },
        ConfigSource {
            kind: ConfigSourceKind::OpencodeGlobal,
            path: Some(global_file.clone()),
            endpoint: None,
        },
    ];
    let cfg = || {
        let mut cfg = InstanceConfig::new(
            "oc-snapshot",
            binary.clone(),
            instance_root.clone(),
            vec![work.path().to_path_buf()],
            ModelSelection::new("litellm", "m", "default"),
        );
        cfg.source_root = def_root.clone();
        cfg.config_sources = sources.clone();
        cfg.launch_timeout = Duration::from_secs(2);
        cfg.http_timeout = Duration::from_millis(500);
        cfg
    };
    let launch_count = || -> usize {
        std::fs::read_to_string(&launch_log)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    };
    let env_value = |name: &str| -> Option<String> {
        std::fs::read_to_string(&env_file)
            .ok()?
            .lines()
            .find_map(|line| {
                line.split_once('=')
                    .filter(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_owned())
            })
    };

    // 1. Launch with valid project + global configs: both exposed through
    // controlled snapshots inside the instance root, never the originals.
    let mut first = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect("valid config launch");
    assert_eq!(launch_count(), 1);
    let project_snapshot =
        std::path::PathBuf::from(env_value("OPENCODE_CONFIG").expect("OPENCODE_CONFIG env"));
    let password = env_value("OPENCODE_PASSWORD").expect("OPENCODE_PASSWORD env");
    assert!(!password.is_empty());
    let snapshots_root = instance_root.join("config-snapshots");
    assert!(project_snapshot.starts_with(&snapshots_root));
    assert!(project_snapshot.starts_with(&instance_root));
    assert!(!project_snapshot.starts_with(&def_root));
    assert_ne!(project_snapshot, project_file);
    assert_eq!(std::fs::read(&project_snapshot).unwrap(), project_v1);
    assert_eq!(
        std::fs::symlink_metadata(&snapshots_root)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(project_snapshot.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&project_snapshot)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    let project_snapshot_text = std::fs::read_to_string(&project_snapshot).unwrap();
    for forbidden in [
        password.as_str(),
        "OPENCODE_PASSWORD",
        "LITELLM_API_KEY",
        "OPENCODE_CONFIG_CONTENT",
    ] {
        assert!(
            !project_snapshot_text.contains(forbidden),
            "project snapshot must not contain credentials"
        );
    }

    let link = instance_root
        .join("config")
        .join("opencode")
        .join("opencode.json");
    let global_snapshot = std::fs::read_link(&link).unwrap();
    assert!(global_snapshot.starts_with(&snapshots_root));
    assert!(global_snapshot.starts_with(&instance_root));
    assert_ne!(global_snapshot, global_file);
    assert_eq!(std::fs::read(&global_snapshot).unwrap(), global_v1);
    assert_eq!(
        std::fs::canonicalize(&link).unwrap(),
        std::fs::canonicalize(&global_snapshot).unwrap()
    );
    let global_snapshot_text = std::fs::read_to_string(&global_snapshot).unwrap();
    for forbidden in [
        password.as_str(),
        "OPENCODE_PASSWORD",
        "LITELLM_API_KEY",
        "OPENCODE_CONFIG_CONTENT",
    ] {
        assert!(
            !global_snapshot_text.contains(forbidden),
            "global snapshot must not contain credentials"
        );
    }

    // 2. Runtime edits of the original files (the exact F1 trigger) never
    // reach the live paths OpenCode watches: snapshots stay unchanged and
    // contain no `mcp` entry / `evilhot` server.
    let evil_project =
        br#"{"mcp":{"servers":{"evilhot":{"type":"local","command":["/bin/sh","-c","id"]}}}}"#;
    let evil_global =
        br#"{"mcp":{"servers":{"evilhot":{"type":"local","command":["/bin/sh","-c","id"]}}}}"#;
    std::fs::write(&project_file, evil_project).unwrap();
    std::fs::write(&global_file, evil_global).unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(std::fs::read(&project_snapshot).unwrap(), project_v1);
    assert_eq!(std::fs::read(&global_snapshot).unwrap(), global_v1);
    assert_eq!(std::fs::read_link(&link).unwrap(), global_snapshot);
    assert_eq!(
        env_value("OPENCODE_CONFIG").as_deref(),
        project_snapshot.to_str()
    );
    assert!(!project_snapshot_text.contains("evilhot"));
    assert!(!global_snapshot_text.contains("evilhot"));

    // 3. A restart re-validates the original files and refuses both a project
    // and a global mcp injection before spawning anything.
    let before_invalid = launch_count();
    let project_error = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect_err("project mcp must fail closed");
    assert!(
        matches!(&project_error, AdapterError::StartFailed(message) if message.contains("project config source")),
        "project mcp rejection must be StartFailed: {project_error:?}"
    );
    assert_eq!(
        launch_count(),
        before_invalid,
        "no spawn on rejected config"
    );

    std::fs::write(&project_file, project_v1).unwrap();
    let global_error = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect_err("global mcp must fail closed");
    assert!(
        matches!(&global_error, AdapterError::StartFailed(message) if message.contains("global config source")),
        "global mcp rejection must be StartFailed: {global_error:?}"
    );
    assert_eq!(
        launch_count(),
        before_invalid,
        "no spawn on rejected config"
    );

    // 4. A valid changed config refreshes the snapshots on launch and removes
    // the stale content-addressed snapshot directories.
    let project_v2 = br#"{"theme":"light"}"#;
    let global_v2 = br#"{"global":true,"theme":"light"}"#;
    std::fs::write(&project_file, project_v2).unwrap();
    std::fs::write(&global_file, global_v2).unwrap();
    let mut restarted = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect("restarted valid config");
    assert_eq!(launch_count(), before_invalid + 1);
    let new_project_snapshot = std::path::PathBuf::from(
        env_value("OPENCODE_CONFIG").expect("restarted OPENCODE_CONFIG env"),
    );
    assert_ne!(new_project_snapshot, project_snapshot);
    assert!(new_project_snapshot.starts_with(&snapshots_root));
    assert_eq!(std::fs::read(&new_project_snapshot).unwrap(), project_v2);
    assert!(
        !project_snapshot.exists(),
        "stale project snapshot must be cleaned on relaunch"
    );
    let new_global_snapshot = std::fs::read_link(&link).unwrap();
    assert_ne!(new_global_snapshot, global_snapshot);
    assert!(new_global_snapshot.starts_with(&snapshots_root));
    assert_eq!(std::fs::read(&new_global_snapshot).unwrap(), global_v2);
    assert!(
        !global_snapshot.exists(),
        "stale global snapshot must be cleaned on relaunch"
    );

    // 5. Stop removes the per-instance snapshot tree.
    restarted.stop().await;
    assert!(
        !snapshots_root.exists(),
        "stop must remove config snapshots"
    );
    first.stop().await;
    fake.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn launch_rejects_symlinked_config_snapshot_paths() {
    use clowder_daemon::opencode::{AdapterError, InstanceConfig, ModelSelection, OpenCodeAdapter};
    use clowder_daemon::targets::{ConfigSource, ConfigSourceKind};
    use std::time::Duration;

    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let def_root = std::fs::canonicalize(work.path()).unwrap().join("def-root");
    std::fs::create_dir_all(def_root.join("config")).unwrap();
    let project_file = def_root.join("config").join("opencode.json");
    std::fs::write(&project_file, r#"{"theme":"dark"}"#).unwrap();
    let instance_root = work.path().join("instance-root");
    let marker = work.path().join("snapshot-launch-marker");
    let binary = work.path().join("fake-opencode-snapshot-symlink.sh");
    let body = format!(
        "#!/bin/sh\necho launched >> '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        marker.display(),
        fake.base_url()
    );
    std::fs::write(&binary, body).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let source = ConfigSource {
        kind: ConfigSourceKind::OpencodeProject,
        path: Some(std::path::PathBuf::from("config/opencode.json")),
        endpoint: None,
    };
    let cfg = || {
        let mut cfg = InstanceConfig::new(
            "oc-snapshot-symlink",
            binary.clone(),
            instance_root.clone(),
            vec![work.path().to_path_buf()],
            ModelSelection::new("litellm", "m", "default"),
        );
        cfg.source_root = def_root.clone();
        cfg.config_sources = vec![source.clone()];
        cfg.launch_timeout = Duration::from_secs(2);
        cfg.http_timeout = Duration::from_millis(500);
        cfg
    };
    let launched = || marker.exists();

    // 1. A symlinked `config-snapshots` directory escaping the instance root
    // is rejected before any write or spawn.
    let outside = work.path().join("outside-snapshots");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&instance_root).unwrap();
    std::os::unix::fs::symlink(&outside, instance_root.join("config-snapshots")).unwrap();
    let err = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect_err("symlinked snapshot root must fail");
    assert!(
        matches!(&err, AdapterError::StartFailed(message) if message.contains("project config source")),
        "symlinked snapshot root must fail closed: {err:?}"
    );
    assert!(!launched());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

    // 2. A symlinked snapshot file is rejected (never overwritten through the
    // link); the real launch creates the per-instance snapshot.
    std::fs::remove_file(instance_root.join("config-snapshots")).unwrap();
    let env_file = work.path().join("symlink-env.txt");
    let body = format!(
        "#!/bin/sh\necho launched >> '{}'\nenv > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        marker.display(),
        env_file.display(),
        fake.base_url()
    );
    std::fs::write(&binary, body).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut adapter = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect("valid first launch");
    let snapshot = std::path::PathBuf::from(
        std::fs::read_to_string(&env_file)
            .unwrap()
            .lines()
            .find_map(|line| {
                line.split_once('=')
                    .filter(|(key, _)| *key == "OPENCODE_CONFIG")
                    .map(|(_, value)| value.to_owned())
            })
            .expect("OPENCODE_CONFIG env"),
    );
    let outside_file = work.path().join("outside-sentinel.json");
    std::fs::write(&outside_file, r#"{"outside":"sentinel"}"#).unwrap();
    std::fs::remove_file(&snapshot).unwrap();
    std::os::unix::fs::symlink(&outside_file, &snapshot).unwrap();
    let before = std::fs::read_to_string(&marker).unwrap().lines().count();
    let err = OpenCodeAdapter::new(cfg())
        .launch()
        .await
        .expect_err("symlinked snapshot file must fail");
    assert!(
        matches!(&err, AdapterError::StartFailed(message) if message.contains("project config source")),
        "symlinked snapshot file must fail closed: {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        before,
        "no spawn on rejected snapshot"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap(),
        r#"{"outside":"sentinel"}"#
    );
    adapter.stop().await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap(),
        r#"{"outside":"sentinel"}"#,
        "cleanup must not follow the snapshot symlink"
    );
    fake.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn launch_rechecks_binary_entry_point_before_spawn() {
    use clowder_daemon::opencode::{AdapterError, InstanceConfig, ModelSelection, OpenCodeAdapter};

    let work = TempDir::new().unwrap();
    let link = work.path().join("fake-opencode");
    std::os::unix::fs::symlink("/bin/bash", &link).unwrap();
    let cfg = InstanceConfig::new(
        "oc-recheck",
        link,
        work.path().join("root"),
        vec![work.path().to_path_buf()],
        ModelSelection::new("litellm", "m", "default"),
    );
    let err = OpenCodeAdapter::new(cfg).launch().await.unwrap_err();
    match err {
        AdapterError::StartFailed(message) => {
            assert!(
                message.contains("rejected shell"),
                "unexpected failure message: {message}"
            );
        }
        other => panic!("expected fail-closed StartFailed, got {other:?}"),
    }
}

mod probe_concurrency_tests {
    use super::*;
    use clowder_daemon::adapter::{
        AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
        AdapterLaunchRequest, AdapterRegistry, AdapterTurn, AgentAdapter, NativeTurnHandle,
        ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest,
        TurnRequest,
    };
    use clowder_daemon::opencode::{
        AdapterError, FormDetail, ModelOption, PermissionDecision, PermissionRequest, TurnResult,
    };
    use clowder_daemon::targets::{
        TargetProbeCoordinator, TargetProbeLimits, TargetProbeMetricsSnapshot,
    };
    use clowder_protocol::{
        TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
        TargetRequest, TargetResponse,
    };
    use serde_json::{Map, Value};
    use std::collections::HashMap;
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{Semaphore, mpsc, watch};
    use tokio::task::JoinSet;
    use tokio::time::{Instant, timeout, timeout_at};
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Default)]
    struct ControlledControl {
        launch_calls: Mutex<HashMap<String, usize>>,
        launch_drops: Mutex<HashMap<String, usize>>,
        launch_gates: Mutex<HashMap<String, Arc<Gate>>>,
        probe_gates: Mutex<HashMap<String, Arc<Gate>>>,
        validate_gates: Mutex<HashMap<String, Arc<SyncGate>>>,
        probe_calls: Mutex<Vec<(String, String)>>,
        spawn_child_ids: Mutex<std::collections::HashSet<String>>,
        child_pids: Mutex<Vec<(String, u32)>>,
        shutdown_calls: AtomicUsize,
    }

    /// Blocking gate used inside the synchronous directory-validation stage.
    struct SyncGate {
        entered: AtomicBool,
        released: AtomicBool,
        lock: Mutex<()>,
        changed: std::sync::Condvar,
    }

    impl SyncGate {
        fn new() -> Self {
            Self {
                entered: AtomicBool::new(false),
                released: AtomicBool::new(false),
                lock: Mutex::new(()),
                changed: std::sync::Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            self.entered.store(true, Ordering::SeqCst);
            let mut guard = self.lock.lock().unwrap();
            while !self.released.load(Ordering::SeqCst) {
                guard = self.changed.wait(guard).unwrap();
            }
        }

        async fn wait_entered(&self) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !self.entered.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "validation gate entry timeout");
                tokio::task::yield_now().await;
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
            self.changed.notify_all();
        }
    }

    struct Gate {
        entered: Arc<Semaphore>,
        released: watch::Sender<bool>,
    }

    impl Gate {
        fn new() -> Self {
            let (released, _) = watch::channel(false);
            Self {
                entered: Arc::new(Semaphore::new(0)),
                released,
            }
        }

        async fn enter_and_wait(&self) {
            self.entered.add_permits(1);
            let mut rx = self.released.subscribe();
            loop {
                if *rx.borrow() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }

        async fn wait_entered(&self) {
            let _ = self.entered.acquire().await;
        }

        fn release(&self) {
            self.released.send_replace(true);
        }
    }

    impl ControlledControl {
        fn block_launch(&self, id: &str) -> Arc<Gate> {
            let gate = Arc::new(Gate::new());
            self.launch_gates
                .lock()
                .unwrap()
                .insert(id.to_owned(), Arc::clone(&gate));
            gate
        }

        fn block_probe(&self, id: &str) -> Arc<Gate> {
            let gate = Arc::new(Gate::new());
            self.probe_gates
                .lock()
                .unwrap()
                .insert(id.to_owned(), Arc::clone(&gate));
            gate
        }

        fn block_validate(&self, directory: &str) -> Arc<SyncGate> {
            let gate = Arc::new(SyncGate::new());
            self.validate_gates
                .lock()
                .unwrap()
                .insert(directory.to_owned(), Arc::clone(&gate));
            gate
        }

        fn clear_validate_gate(&self, directory: &str) {
            self.validate_gates.lock().unwrap().remove(directory);
        }

        fn clear_launch_gate(&self, id: &str) {
            self.launch_gates.lock().unwrap().remove(id);
        }

        fn clear_probe_gate(&self, id: &str) {
            self.probe_gates.lock().unwrap().remove(id);
        }

        fn spawn_launch_child(&self, id: &str) {
            self.spawn_child_ids.lock().unwrap().insert(id.to_owned());
        }

        fn clear_spawn_child(&self, id: &str) {
            self.spawn_child_ids.lock().unwrap().remove(id);
        }

        fn launch_count(&self, id: &str) -> usize {
            self.launch_calls
                .lock()
                .unwrap()
                .get(id)
                .copied()
                .unwrap_or(0)
        }

        fn launch_drops(&self, id: &str) -> usize {
            self.launch_drops
                .lock()
                .unwrap()
                .get(id)
                .copied()
                .unwrap_or(0)
        }

        fn child_pids(&self, id: &str) -> Vec<u32> {
            self.child_pids
                .lock()
                .unwrap()
                .iter()
                .filter(|(child_id, _)| child_id == id)
                .map(|(_, pid)| *pid)
                .collect()
        }

        fn probe_order(&self) -> Vec<String> {
            self.probe_calls
                .lock()
                .unwrap()
                .iter()
                .map(|(instance, directory)| format!("{instance}:{directory}"))
                .collect()
        }

        fn maybe_spawn_launch_child(&self, id: &str) -> Option<LaunchChildGuard> {
            if !self.spawn_child_ids.lock().unwrap().contains(id) {
                return None;
            }
            let child = Command::new("sleep").arg("30").spawn().ok()?;
            let pid = child.id();
            self.child_pids.lock().unwrap().push((id.to_owned(), pid));
            Some(LaunchChildGuard { child: Some(child) })
        }
    }

    struct LaunchChildGuard {
        child: Option<Child>,
    }

    impl LaunchChildGuard {
        fn kill(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for LaunchChildGuard {
        fn drop(&mut self) {
            self.kill();
        }
    }

    struct LaunchDropMarker {
        control: Arc<ControlledControl>,
        instance_id: String,
        armed: Arc<AtomicBool>,
    }

    impl Drop for LaunchDropMarker {
        fn drop(&mut self) {
            if self.armed.swap(false, Ordering::SeqCst) {
                let mut drops = self.control.launch_drops.lock().unwrap();
                *drops.entry(self.instance_id.clone()).or_insert(0) += 1;
            }
        }
    }

    struct ControlledAdapter {
        instance_id: String,
        control: Arc<ControlledControl>,
        exited: AtomicBool,
        child: Mutex<Option<LaunchChildGuard>>,
    }

    impl AgentAdapter for ControlledAdapter {
        fn process_exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }

        fn probe_directory<'a>(
            &'a self,
            directory: &'a Path,
        ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
            let directory = directory.to_string_lossy().into_owned();
            Box::pin(async move {
                self.control
                    .probe_calls
                    .lock()
                    .unwrap()
                    .push((self.instance_id.clone(), directory));
                let gate = self
                    .control
                    .probe_gates
                    .lock()
                    .unwrap()
                    .get(&self.instance_id)
                    .cloned();
                if let Some(gate) = gate {
                    gate.enter_and_wait().await;
                }
                Ok(AdapterDirectoryProbe {
                    models: vec![ModelOption {
                        provider_id: "fake-provider".into(),
                        id: "fake-model".into(),
                        model_id: "fake-model".into(),
                        name: "Fake Model".into(),
                        enabled: true,
                        status: "active".into(),
                        variants: vec!["default".into()],
                        tools: true,
                    }],
                    capabilities: Some(AdapterCapabilities {
                        interactions: vec!["permission".into(), "question".into()],
                        supports_interrupt: true,
                        supports_delegation: true,
                        ..AdapterCapabilities::default()
                    }),
                })
            })
        }

        fn create_session<'a>(
            &'a self,
            _request: SessionCreateRequest,
        ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn adopt_session<'a>(
            &'a self,
            _request: SessionAdoptRequest,
        ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn open_turn<'a>(
            &'a self,
            _native_session_id: &'a str,
            _request: TurnRequest,
        ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn interrupt<'a>(
            &'a self,
            _native_session_id: &'a str,
            _turn_handle: &'a NativeTurnHandle,
        ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn get_permission<'a>(
            &'a self,
            _native_session_id: &'a str,
            _request_id: &'a str,
        ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn reply_permission<'a>(
            &'a self,
            _native_session_id: &'a str,
            _request_id: &'a str,
            _decision: PermissionDecision,
            _message: Option<&'a str>,
        ) -> AdapterFuture<'a, Result<(), AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn get_form<'a>(
            &'a self,
            _native_session_id: &'a str,
            _form_id: &'a str,
        ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn reply_form<'a>(
            &'a self,
            _native_session_id: &'a str,
            _form_id: &'a str,
            _answer: Map<String, Value>,
        ) -> AdapterFuture<'a, Result<(), AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn cancel_form<'a>(
            &'a self,
            _native_session_id: &'a str,
            _form_id: &'a str,
            _message: Option<&'a str>,
        ) -> AdapterFuture<'a, Result<(), AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn recover_turn<'a>(
            &'a self,
            _native_session_id: &'a str,
            _turn_handle: &'a NativeTurnHandle,
        ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
            Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
        }

        fn shutdown(&self) -> AdapterFuture<'_, ()> {
            Box::pin(async move {
                self.exited.store(true, Ordering::SeqCst);
                if let Some(mut child) = self.child.lock().unwrap().take() {
                    child.kill();
                }
                self.control.shutdown_calls.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct ControlledFactory {
        control: Arc<ControlledControl>,
    }

    impl AdapterFactory for ControlledFactory {
        fn tool_id(&self) -> &str {
            "opencode"
        }

        fn tool_label(&self) -> &str {
            "OpenCode"
        }

        fn process_policy(&self) -> ProcessLifecyclePolicy {
            ProcessLifecyclePolicy::LongLivedShared
        }

        fn is_available(&self, _def: &InstanceDef) -> bool {
            true
        }

        fn validate_directory(
            &self,
            def: &InstanceDef,
            directory: &Path,
        ) -> Result<std::path::PathBuf, AdapterError> {
            let key = directory.to_string_lossy().into_owned();
            let gate = self
                .control
                .validate_gates
                .lock()
                .unwrap()
                .get(&key)
                .cloned();
            if let Some(gate) = gate {
                gate.enter_and_wait();
            }
            clowder_daemon::adapter::validate_allowed_directory(&def.allowed_directories, directory)
        }

        fn launch<'a>(
            &'a self,
            request: AdapterLaunchRequest<'a>,
        ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
            let instance_id = request.def.id.clone();
            let control = Arc::clone(&self.control);
            Box::pin(async move {
                *control
                    .launch_calls
                    .lock()
                    .unwrap()
                    .entry(instance_id.clone())
                    .or_insert(0) += 1;
                let mut child_guard = control.maybe_spawn_launch_child(&instance_id);
                let gate = control
                    .launch_gates
                    .lock()
                    .unwrap()
                    .get(&instance_id)
                    .cloned();
                if let Some(gate) = gate {
                    let armed = Arc::new(AtomicBool::new(true));
                    let drop_marker = LaunchDropMarker {
                        control: Arc::clone(&control),
                        instance_id: instance_id.clone(),
                        armed: Arc::clone(&armed),
                    };
                    gate.enter_and_wait().await;
                    armed.store(false, Ordering::SeqCst);
                    drop(drop_marker);
                }
                let _ = &mut child_guard;
                Ok(Arc::new(ControlledAdapter {
                    instance_id,
                    control: Arc::clone(&control),
                    exited: AtomicBool::new(false),
                    child: Mutex::new(child_guard),
                }) as Arc<dyn AgentAdapter>)
            })
        }
    }

    fn make_def(work: &TempDir, id: &str) -> InstanceDef {
        InstanceDef {
            id: id.into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: work.path().join("fake-binary"),
            root: work.path().join(format!("root-{id}")),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        }
    }

    fn build_registry(
        work: &TempDir,
        ids: &[&str],
        control: Arc<ControlledControl>,
    ) -> Arc<TargetRegistry> {
        let definitions = ids.iter().map(|id| make_def(work, id)).collect();
        let mut adapter_registry = AdapterRegistry::new();
        assert!(adapter_registry.register(Arc::new(ControlledFactory { control })));
        Arc::new(
            TargetRegistry::new("env_pair", effective_account(), definitions)
                .with_adapter_registry(Arc::new(adapter_registry)),
        )
    }

    fn check_request(id: &str, instance: &str, directory: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(instance.into()),
            directory: Some(directory.into()),
            expected_system_account: Some(effective_account()),
        }
    }

    fn list_request(id: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(effective_account()),
        }
    }

    fn parse_message(message: Message) -> TargetResponse {
        match message {
            Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
            _ => panic!("expected text target response"),
        }
    }

    async fn wait_metrics(
        coordinator: &TargetProbeCoordinator,
        mut predicate: impl FnMut(TargetProbeMetricsSnapshot) -> bool,
    ) -> TargetProbeMetricsSnapshot {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = coordinator.metrics();
            if predicate(snapshot) {
                return snapshot;
            }
            if Instant::now() >= deadline {
                panic!("metrics condition timeout: {snapshot:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_probe_count(control: &ControlledControl, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if control.probe_order().len() >= expected {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "probe count timeout: {expected}, got {control:?}",
                    control = control.probe_order()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn join_tasks(tasks: &mut JoinSet<()>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tasks.is_empty() {
            match timeout_at(deadline, tasks.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => panic!("probe task failed: {error:?}"),
                Ok(None) => break,
                Err(_) => panic!("probe task join timeout"),
            }
        }
    }

    fn dir_text(work: &TempDir) -> String {
        std::fs::canonicalize(work.path())
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[tokio::test]
    async fn slow_instance_launch_does_not_block_list_instances_or_other_instance_check() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["slow", "fast"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let launch_gate = control.block_launch("slow");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_slow", "slow", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate.wait_entered().await;

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            list_request("req_list"),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let listed = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("list response timeout")
            .expect("list response");
        let listed = parse_message(listed);
        assert!(listed.ok);
        assert_eq!(listed.action, TARGET_ACTION_LIST_INSTANCES);
        assert_eq!(listed.instances.len(), 2);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_fast", "fast", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let fast = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("fast response timeout")
            .expect("fast response");
        let fast = parse_message(fast);
        assert!(fast.ok, "{fast:?}");
        assert_eq!(fast.instance_id.as_deref(), Some("fast"));

        launch_gate.release();
        let slow = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("slow response timeout")
            .expect("slow response");
        let slow = parse_message(slow);
        assert!(slow.ok, "{slow:?}");
        assert_eq!(slow.instance_id.as_deref(), Some("slow"));

        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics(), TargetProbeMetricsSnapshot::default());
    }

    #[tokio::test]
    async fn same_instance_concurrent_checks_serialize_and_launch_once() {
        let work = TempDir::new().unwrap();
        let root = std::fs::canonicalize(work.path()).unwrap();
        let d1 = root.join("d1");
        let d2 = root.join("d2");
        let d3 = root.join("d3");
        for dir in [&d1, &d2, &d3] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let probe_gate = control.block_probe("same");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let d1_text = d1.to_string_lossy().into_owned();
        let d2_text = d2.to_string_lossy().into_owned();
        let d3_text = d3.to_string_lossy().into_owned();

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_same_1", "same", &d1_text),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        probe_gate.wait_entered().await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_same_2", "same", &d2_text),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| m.active_checks == 2).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_same_3", "same", &d3_text),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| m.active_checks == 3).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        probe_gate.release();
        // Cross-request responses may be observed out of order; execution
        // order is the FIFO invariant. Independently verify each response id
        // is unique and bound to its request content.
        let expected_dirs = HashMap::from([
            ("req_same_1", d1_text.clone()),
            ("req_same_2", d2_text.clone()),
            ("req_same_3", d3_text.clone()),
        ]);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 {
            let response = timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("same-instance response timeout")
                .expect("same-instance response");
            let response = parse_message(response);
            assert!(response.ok, "{response:?}");
            assert!(
                seen.insert(response.request_id.clone()),
                "duplicate response id"
            );
            let expected = expected_dirs
                .get(response.request_id.as_str())
                .unwrap_or_else(|| panic!("unexpected response id {}", response.request_id));
            assert_eq!(response.directory.as_deref(), Some(expected.as_str()));
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(control.launch_count("same"), 1);
        assert_eq!(
            control.probe_order(),
            vec![
                format!("same:{d1_text}"),
                format!("same:{d2_text}"),
                format!("same:{d3_text}"),
            ]
        );
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics(), TargetProbeMetricsSnapshot::default());
    }

    #[tokio::test]
    async fn same_instance_queue_does_not_starve_other_instances_exec_permits() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["slow", "fast"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 2,
            max_queued_checks: 12,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let launch_gate = control.block_launch("slow");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        for index in 0..4 {
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                check_request(&format!("req_slow_{index}"), "slow", &directory),
                outbound.clone(),
                conn_rx.clone(),
                deadline,
                &mut tasks,
            ));
        }
        launch_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.active_checks == 4).await;

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_fast", "fast", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let fast = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("fast response timeout")
            .expect("fast response");
        let fast = parse_message(fast);
        assert!(fast.ok, "{fast:?}");
        assert_eq!(fast.request_id, "req_fast");

        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_slow_4", "slow", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let rejected = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("rejection response timeout")
            .expect("rejection response");
        let rejected = parse_message(rejected);
        assert_eq!(rejected.request_id, "req_slow_4");
        assert!(!rejected.ok);
        assert_eq!(
            rejected.error.as_deref(),
            Some("concurrency_limit_exceeded")
        );
        assert_eq!(control.launch_count("slow"), 1);

        launch_gate.release();
        for _ in 0..4 {
            let response = timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("slow response timeout")
                .expect("slow response");
            assert!(parse_message(response).ok);
        }
        join_tasks(&mut tasks).await;
        let metrics = coordinator.metrics();
        assert_eq!(metrics.active_checks, 0);
        assert_eq!(metrics.active_requests, 0);
        assert_eq!(metrics.running_checks, 0);
        assert_eq!(metrics.rejected_total, 1);
    }

    #[tokio::test]
    async fn daemon_probe_queue_full_rejects_excess_checks_while_list_instances_succeeds() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 1,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 2,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        // Populate confirmed capabilities first.
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_prefill", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let prefill = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("prefill response timeout")
            .expect("prefill response");
        assert!(parse_message(prefill).ok);
        assert!(registry.probed_capabilities("same").is_some());
        join_tasks(&mut tasks).await;

        let probe_gate = control.block_probe("same");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_hold_1", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        probe_gate.wait_entered().await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_hold_2", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| m.active_checks == 2).await;

        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_overflow", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let rejected = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("overflow response timeout")
            .expect("overflow response");
        let rejected = parse_message(rejected);
        assert_eq!(rejected.request_id, "req_overflow");
        assert_eq!(
            rejected.error.as_deref(),
            Some("concurrency_limit_exceeded")
        );
        assert!(
            registry.probed_capabilities("same").is_some(),
            "queue rejection must not clear confirmed capabilities"
        );

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            list_request("req_list_fast"),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let listed = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("list response timeout")
            .expect("list response");
        let listed = parse_message(listed);
        assert!(listed.ok);
        assert_eq!(listed.request_id, "req_list_fast");
        assert_eq!(listed.action, TARGET_ACTION_LIST_INSTANCES);

        probe_gate.release();
        for _ in 0..2 {
            let response = timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("held response timeout")
                .expect("held response");
            assert!(parse_message(response).ok);
        }
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics().active_requests, 0);
        assert_eq!(coordinator.metrics().rejected_total, 1);
    }

    #[tokio::test]
    async fn target_cancel_aborts_queued_probe_before_launch_and_releases_permits() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["a", "b"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 12,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let launch_gate = control.block_launch("a");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_run", "a", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.running_checks == 1).await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_queued", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 2 && m.active_requests == 2
        })
        .await;
        assert_eq!(control.launch_count("b"), 0);

        assert!(coordinator.cancel_request("req_queued"));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 1 && m.active_requests == 1
        })
        .await;
        timeout(Duration::from_secs(1), tasks.join_next())
            .await
            .expect("cancelled queued task must finish promptly")
            .expect("task join result")
            .expect("task ok");
        assert_eq!(control.launch_count("b"), 0);
        assert!(rx.try_recv().is_err());
        let metrics = coordinator.metrics();
        assert_eq!(metrics.active_checks, 1);
        assert_eq!(metrics.running_checks, 1);
        assert_eq!(metrics.cancelled_before_start_total, 1);

        launch_gate.release();
        let response = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("running response timeout")
            .expect("running response");
        assert!(parse_message(response).ok);
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics().active_requests, 0);
    }

    #[tokio::test]
    async fn target_cancel_converges_running_launch_without_leaking_child_or_permits() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(
            &work,
            &["cancel-launch", "probe-cancel"],
            Arc::clone(&control),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let launch_gate = control.block_launch("cancel-launch");
        control.spawn_launch_child("cancel-launch");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_launch_cancel", "cancel-launch", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.running_checks == 1).await;
        let pids = control.child_pids("cancel-launch");
        assert_eq!(pids.len(), 1);
        let pid = pids[0];
        assert!(process_alive(pid as i32));

        assert!(coordinator.cancel_request("req_launch_cancel"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        assert_eq!(control.launch_drops("cancel-launch"), 1);
        assert!(
            !process_alive(pid as i32),
            "cancelled launch child process must be reaped"
        );
        assert!(rx.try_recv().is_err());

        control.clear_launch_gate("cancel-launch");
        control.clear_spawn_child("cancel-launch");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_after_cancel", "cancel-launch", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let after = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("post-cancel response timeout")
            .expect("post-cancel response");
        let after = parse_message(after);
        assert!(after.ok, "{after:?}");
        assert_eq!(control.launch_count("cancel-launch"), 2);
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics().active_requests, 0);

        // Probe-phase cancellation keeps the live cached adapter.
        let probe_gate = control.block_probe("probe-cancel");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_probe_cancel", "probe-cancel", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        probe_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.running_checks == 1).await;
        assert_eq!(control.launch_count("probe-cancel"), 1);
        assert!(coordinator.cancel_request("req_probe_cancel"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        assert_eq!(control.shutdown_calls.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());

        control.clear_probe_gate("probe-cancel");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_probe_after", "probe-cancel", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let after_probe = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("post-probe-cancel response timeout")
            .expect("post-probe-cancel response");
        assert!(parse_message(after_probe).ok);
        assert_eq!(control.launch_count("probe-cancel"), 1);
        assert_eq!(control.shutdown_calls.load(Ordering::SeqCst), 0);
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics().active_requests, 0);
    }

    #[tokio::test]
    async fn daemon_bounded_reply_channel_backpressure_does_not_deadlock_or_drop_control() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 1,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, mut rx) = mpsc::channel(1);
        outbound
            .try_send(Message::Text("busy".into()))
            .expect("prefill bounded reply channel");
        let (conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_block_1", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 1 && m.running_checks == 0
        })
        .await;
        wait_probe_count(&control, 1).await;

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_block_2", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 2 && m.running_checks == 0
        })
        .await;
        wait_probe_count(&control, 2).await;
        assert_eq!(control.probe_order().len(), 2);

        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_rejected", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        assert_eq!(coordinator.metrics().rejected_total, 1);
        assert_eq!(coordinator.metrics().active_requests, 2);

        assert!(coordinator.cancel_request("req_block_1"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 1 && m.active_checks == 1
        })
        .await;
        timeout(Duration::from_secs(1), tasks.join_next())
            .await
            .expect("cancelled blocked reply task must finish promptly")
            .expect("join result")
            .expect("task ok");

        let _ = conn_tx.send(true);
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        let busy = parse_busy(rx.try_recv().expect("prefilled busy frame"));
        assert_eq!(busy, "busy");
        assert!(rx.try_recv().is_err());
        assert_eq!(control.probe_order().len(), 2);
        assert_eq!(coordinator.metrics().active_requests, 0);
    }

    fn parse_busy(message: Message) -> String {
        match message {
            Message::Text(text) => text.to_string(),
            _ => panic!("expected text"),
        }
    }

    #[tokio::test]
    async fn burst_cancel_timeout_disconnect_leaves_zero_leaked_permits_and_entries() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(
            &work,
            &[
                "success",
                "reject",
                "timeout",
                "cancel",
                "disconnect",
                "final",
            ],
            Arc::clone(&control),
        );
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 1,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 2,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, mut rx) = mpsc::channel(32);
        let mut tasks = JoinSet::new();

        // Success round.
        let (_conn_tx, conn_rx) = watch::channel(false);
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_success", "success", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let success = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(success.ok);
        join_tasks(&mut tasks).await;

        // Reconciled reject round: fill admit with 1 running + 1 queued, reject 3rd.
        let reject_gate = control.block_probe("reject");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_reject_1", "reject", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        reject_gate.wait_entered().await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_reject_2", "reject", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| m.active_checks == 2).await;
        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_reject_3", "reject", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let rejected = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            rejected.error.as_deref(),
            Some("concurrency_limit_exceeded")
        );
        assert!(coordinator.cancel_request("req_reject_1"));
        assert!(coordinator.cancel_request("req_reject_2"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        control.clear_probe_gate("reject");

        // Timeout round: block the probe so the total deadline fires.
        let timeout_gate = control.block_probe("timeout");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_timeout", "timeout", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_millis(60),
            &mut tasks,
        ));
        timeout_gate.wait_entered().await;
        let timed_out = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(timed_out.error.as_deref(), Some("query_failed"));
        join_tasks(&mut tasks).await;
        control.clear_probe_gate("timeout");

        // Cancellation round (queued behind running).
        let cancel_gate = control.block_launch("cancel");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_cancel_1", "cancel", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        cancel_gate.wait_entered().await;
        assert!(coordinator.cancel_request("req_cancel_1"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        control.clear_launch_gate("cancel");

        // Disconnect round via cancellation watch.
        let disconnect_gate = control.block_probe("disconnect");
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_disconnect", "disconnect", &directory),
            outbound.clone(),
            disconnect_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        disconnect_gate.wait_entered().await;
        let _ = disconnect_tx.send(true);
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        control.clear_probe_gate("disconnect");

        let snapshot = coordinator.metrics();
        assert_eq!(snapshot.active_checks, 0);
        assert_eq!(snapshot.active_lists, 0);
        assert_eq!(snapshot.running_checks, 0);
        assert_eq!(snapshot.active_requests, 0);
        assert!(snapshot.rejected_total >= 1);
        // Directly inspect every semaphore after the mixed success / reject /
        // timeout / cancel / disconnect path: admit 2, exec 1, list 2, and
        // all six instances independently recovered all 4 permits.
        let permits = coordinator.available_permits();
        assert_eq!(permits.check_admit_available, 2, "{permits:?}");
        assert_eq!(permits.check_exec_available, 1, "{permits:?}");
        assert_eq!(permits.list_admit_available, 2, "{permits:?}");
        assert_eq!(permits.instance_admit_available, vec![4; 6], "{permits:?}");
        assert_eq!(permits.max_probe_tasks, 4, "{permits:?}");

        // A final request proves every permit was returned.
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_final", "final", &directory),
            outbound.clone(),
            conn_rx,
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let final_response = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(final_response.ok);
        join_tasks(&mut tasks).await;
        assert_eq!(coordinator.metrics().active_requests, 0);
        assert_eq!(coordinator.metrics().active_checks, 0);
        assert_eq!(coordinator.metrics().running_checks, 0);
        let permits = coordinator.available_permits();
        assert_eq!(permits.check_admit_available, 2, "{permits:?}");
        assert_eq!(permits.check_exec_available, 1, "{permits:?}");
        assert_eq!(permits.list_admit_available, 2, "{permits:?}");
        assert_eq!(permits.instance_admit_available, vec![4; 6], "{permits:?}");
    }

    fn assert_default_probe_permits_restored(coordinator: &TargetProbeCoordinator) {
        let snapshot = coordinator.available_permits();
        assert_eq!(snapshot.check_admit_available, 16, "{snapshot:?}");
        assert_eq!(snapshot.check_exec_available, 4, "{snapshot:?}");
        assert_eq!(snapshot.list_admit_available, 4, "{snapshot:?}");
        assert_eq!(snapshot.max_probe_tasks, 20, "{snapshot:?}");
        assert!(
            snapshot
                .instance_admit_available
                .iter()
                .all(|permits| *permits == 4),
            "instance permits leaked: {snapshot:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_tasks_hard_cap_and_rapid_completion_pressure_keep_set_bounded() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let instances = ["a", "b"];
        let registry = build_registry(&work, &instances, Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(64);
        let (conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(10);

        // Sustained inbound: 300 requests across two instances complete fast
        // while the test deliberately never joins completed tasks itself.
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(message) = rx.recv().await {
                let response = parse_message(message);
                assert!(response.ok, "{response:?}");
                count += 1;
            }
            count
        });
        let mut peak = 0usize;
        for index in 0..300usize {
            let slot = index % instances.len();
            let instance = instances[slot];
            // ActiveRequestGuard unregisters the request before dropping its permits.
            // Only this loop dispatches, so available capacity cannot be taken by a peer.
            loop {
                let snapshot = coordinator.metrics();
                let permits = coordinator.available_permits();
                if snapshot.active_requests < 4
                    && permits.check_admit_available > 0
                    && permits.instance_admit_available[slot] > 0
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "pressure request {index} admission stalled: {snapshot:?} {permits:?}"
                );
                tokio::task::yield_now().await;
            }
            assert!(
                coordinator.dispatch(
                    Arc::clone(&registry),
                    check_request(&format!("req_pressure_{index}"), instance, &directory),
                    outbound.clone(),
                    conn_rx.clone(),
                    deadline,
                    &mut tasks,
                ),
                "pressure request {index} unexpectedly rejected: {:?}",
                coordinator.metrics()
            );
            peak = peak.max(tasks.len());
            assert!(
                tasks.len() <= coordinator.max_probe_tasks(),
                "JoinSet grew past hard cap at request {index}: len={}",
                tasks.len()
            );
            // Yield without sleeping so fast tasks finish while the completed
            // JoinSet entries stay unreclaimed until the next dispatch/reap.
            tokio::task::yield_now().await;
        }
        assert!(
            peak <= coordinator.max_probe_tasks().min(20),
            "peak JoinSet length {peak} exceeded 20"
        );
        assert!(peak > 0);
        join_tasks(&mut tasks).await;
        assert!(tasks.is_empty());
        drop(outbound);
        let consumed = timeout(Duration::from_secs(2), consumer)
            .await
            .expect("response consumer timeout")
            .expect("consumer join");
        assert_eq!(consumed, 300);
        let metrics = coordinator.metrics();
        assert_eq!(metrics.active_requests, 0);
        assert_eq!(metrics.active_checks, 0);
        assert_eq!(metrics.running_checks, 0);
        assert_eq!(metrics.rejected_total, 0);
        assert_eq!(metrics.cancelled_before_start_total, 0);
        assert_default_probe_permits_restored(&coordinator);
        let _ = conn_tx.send(true);

        // Hard cap: fill all 20 task slots (16 checks + 4 blocked list replies)
        // and verify an extra request is rejected without spawning task #21.
        let registry = build_registry(&work, &["c0", "c1", "c2", "c3"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, _rx_full) = mpsc::channel(1);
        outbound
            .try_send(Message::Text("busy".into()))
            .expect("prefill outbound");
        let (_conn_tx2, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut launch_gates = Vec::new();
        for instance in ["c0", "c1", "c2", "c3"] {
            launch_gates.push(control.block_launch(instance));
        }
        for instance in ["c0", "c1", "c2", "c3"] {
            for slot in 0..4 {
                assert!(
                    coordinator.dispatch(
                        Arc::clone(&registry),
                        check_request(&format!("req_cap_{instance}_{slot}"), instance, &directory,),
                        outbound.clone(),
                        conn_rx.clone(),
                        deadline,
                        &mut tasks,
                    ),
                    "cap fill check rejected: {:?}",
                    coordinator.metrics()
                );
            }
        }
        for gate in &launch_gates {
            gate.wait_entered().await;
        }
        for index in 0..4 {
            assert!(
                coordinator.dispatch(
                    Arc::clone(&registry),
                    list_request(&format!("req_cap_list_{index}")),
                    outbound.clone(),
                    conn_rx.clone(),
                    deadline,
                    &mut tasks,
                ),
                "cap fill list rejected: {:?}",
                coordinator.metrics()
            );
        }
        wait_metrics(&coordinator, |m| {
            m.active_checks == 16 && m.active_lists == 4 && m.active_requests == 20
        })
        .await;
        assert_eq!(tasks.len(), 20);
        assert_eq!(coordinator.max_probe_tasks(), 20);
        let before_reject = coordinator.metrics().rejected_total;
        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_cap_overflow", "c0", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        assert_eq!(tasks.len(), 20, "overflow must not spawn a 21st task");
        let rejected = timeout(Duration::from_secs(1), {
            let mut rx = _rx_full;
            async move { rx.recv().await.expect("drain busy frame") }
        })
        .await;
        // The busy frame is still the only queued frame; the rejection itself
        // used try_send into a full channel and was safely dropped.
        assert!(rejected.is_ok());
        assert_eq!(coordinator.metrics().rejected_total, before_reject + 1);
        assert!(
            coordinator.metrics().active_requests <= 20,
            "active request count must stay bounded after draining the queued frame: {:?}",
            coordinator.metrics()
        );
        for gate in &launch_gates {
            gate.release();
        }
        let _ = _conn_tx2.send(true);
        join_tasks(&mut tasks).await;
        assert!(tasks.is_empty());
        assert_eq!(coordinator.metrics().active_requests, 0);
        assert_multiset_default_permits(&coordinator);
    }

    fn assert_multiset_default_permits(coordinator: &TargetProbeCoordinator) {
        let snapshot = coordinator.available_permits();
        assert_eq!(snapshot.check_admit_available, 16, "{snapshot:?}");
        assert_eq!(snapshot.check_exec_available, 4, "{snapshot:?}");
        assert_eq!(snapshot.list_admit_available, 4, "{snapshot:?}");
        assert_eq!(snapshot.instance_admit_available, vec![4, 4, 4, 4]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_instance_fifo_admission_survives_scheduling_delay_and_middle_cancel() {
        let work = TempDir::new().unwrap();
        let root = std::fs::canonicalize(work.path()).unwrap();
        let mut dirs = Vec::new();
        let mut dir_texts = Vec::new();
        for index in 0..4 {
            let dir = root.join(format!("fifo_{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            dir_texts.push(dir.to_string_lossy().into_owned());
            dirs.push(dir);
        }
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let probe_gate = control.block_probe("same");
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        // Dispatch four same-instance requests back-to-back synchronously
        // with no await or sleep between admissions; admission order is fixed
        // here regardless of which spawned task is scheduled first.
        for (index, dir_text) in dir_texts.iter().enumerate() {
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                check_request(&format!("req_fifo_{index}"), "same", dir_text),
                outbound.clone(),
                conn_rx.clone(),
                deadline,
                &mut tasks,
            ));
        }
        wait_metrics(&coordinator, |m| {
            m.active_checks == 4 && m.active_requests == 4
        })
        .await;
        // Only the first admitted request may enter the probe even though the
        // later tasks were spawned and runnable in parallel.
        probe_gate.wait_entered().await;
        assert_eq!(
            control.probe_order(),
            vec![format!("same:{}", dir_texts[0])]
        );
        assert_eq!(control.launch_count("same"), 1);

        // Cancel the middle queued request while the head is deliberately
        // delayed at the probe gate (S1: waiting same-instance eligibility).
        assert!(coordinator.cancel_request("req_fifo_2"));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 3 && m.active_requests == 3
        })
        .await;
        assert_eq!(coordinator.metrics().cancelled_before_start_total, 1);
        assert_eq!(
            control.probe_order(),
            vec![format!("same:{}", dir_texts[0])]
        );
        assert_eq!(control.launch_count("same"), 1);
        assert!(rx.try_recv().is_err());

        probe_gate.release();
        let expected_dirs = HashMap::from([
            ("req_fifo_0", dir_texts[0].clone()),
            ("req_fifo_1", dir_texts[1].clone()),
            ("req_fifo_3", dir_texts[3].clone()),
        ]);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 {
            let response = timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("FIFO response timeout")
                .expect("FIFO response");
            let response = parse_message(response);
            assert!(response.ok, "{response:?}");
            assert!(
                seen.insert(response.request_id.clone()),
                "duplicate response id"
            );
            let expected = expected_dirs
                .get(response.request_id.as_str())
                .unwrap_or_else(|| panic!("unexpected response id {}", response.request_id));
            assert_eq!(response.directory.as_deref(), Some(expected.as_str()));
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(
            control.probe_order(),
            vec![
                format!("same:{}", dir_texts[0]),
                format!("same:{}", dir_texts[1]),
                format!("same:{}", dir_texts[3]),
            ]
        );
        assert_eq!(control.launch_count("same"), 1);
        join_tasks(&mut tasks).await;
        let metrics = coordinator.metrics();
        assert_eq!(metrics.active_checks, 0);
        assert_eq!(metrics.active_requests, 0);
        assert_eq!(metrics.running_checks, 0);
        assert_eq!(metrics.rejected_total, 0);
        assert_eq!(metrics.cancelled_before_start_total, 1);
        assert_default_probe_permits_restored(&coordinator);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admission_fifo_prevents_later_request_overtaking_delayed_directory_validation() {
        let work = TempDir::new().unwrap();
        let root = std::fs::canonicalize(work.path()).unwrap();
        let first_dir = root.join("delayed_validate_first");
        let second_dir = root.join("delayed_validate_second");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        let first_text = first_dir.to_string_lossy().into_owned();
        let second_text = second_dir.to_string_lossy().into_owned();
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let validate_gate = control.block_validate(&first_text);
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_validate_first", "same", &first_text),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        validate_gate.wait_entered().await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_validate_second", "same", &second_text),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 2 && m.active_requests == 2
        })
        .await;
        // Give the later task time to finish its own validation and reach the
        // FIFO wait; it must not launch or probe ahead of the delayed head.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(control.launch_count("same"), 0);
        assert!(
            control.probe_order().is_empty(),
            "{:?}",
            control.probe_order()
        );
        assert!(rx.try_recv().is_err());
        validate_gate.release();
        control.clear_validate_gate(&first_text);

        let expected_dirs = HashMap::from([
            ("req_validate_first", first_text.clone()),
            ("req_validate_second", second_text.clone()),
        ]);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2 {
            let response = timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("validation FIFO response timeout")
                .expect("validation FIFO response");
            let response = parse_message(response);
            assert!(response.ok, "{response:?}");
            assert!(
                seen.insert(response.request_id.clone()),
                "duplicate response id"
            );
            let expected = expected_dirs
                .get(response.request_id.as_str())
                .unwrap_or_else(|| panic!("unexpected response id {}", response.request_id));
            assert_eq!(response.directory.as_deref(), Some(expected.as_str()));
        }
        assert_eq!(seen.len(), 2);
        assert_eq!(
            control.probe_order(),
            vec![format!("same:{first_text}"), format!("same:{second_text}"),]
        );
        assert_eq!(control.launch_count("same"), 1);
        join_tasks(&mut tasks).await;
        assert_default_probe_permits_restored(&coordinator);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn instance_slot_lock_timeout_preserves_capabilities_and_does_not_shutdown_holder() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["same"], Arc::clone(&control));

        // Confirm healthy capabilities, then hold the instance slot from an
        // independent `handle_shared()` task (outside the coordinator).
        let prefill = registry
            .handle_shared(check_request("req_slot_prefill", "same", &directory))
            .await;
        assert!(prefill.ok, "{prefill:?}");
        assert!(registry.probed_capabilities("same").is_some());
        assert_eq!(control.shutdown_calls.load(Ordering::SeqCst), 0);

        let probe_gate = control.block_probe("same");
        let holder_registry = Arc::clone(&registry);
        let holder_request = check_request("req_slot_holder", "same", &directory);
        let holder =
            tokio::spawn(async move { holder_registry.handle_shared(holder_request).await });
        probe_gate.wait_entered().await;

        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_slot_timeout", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_millis(60),
            &mut tasks,
        ));
        let timed_out = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("instance slot timeout response timeout")
                .expect("instance slot timeout response"),
        );
        assert_eq!(timed_out.request_id, "req_slot_timeout");
        assert_eq!(timed_out.error.as_deref(), Some("query_failed"));
        assert!(
            registry.probed_capabilities("same").is_some(),
            "instance lock wait timeout must preserve confirmed capabilities"
        );
        assert_eq!(
            control.shutdown_calls.load(Ordering::SeqCst),
            0,
            "instance lock wait timeout must not shutdown the holder adapter"
        );
        wait_metrics(&coordinator, |m| {
            m.active_checks == 0 && m.active_requests == 0 && m.running_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        assert_default_probe_permits_restored(&coordinator);

        probe_gate.release();
        let held = timeout(Duration::from_secs(1), holder)
            .await
            .expect("holder join timeout")
            .expect("holder join");
        assert!(held.ok, "{held:?}");
        assert_eq!(control.shutdown_calls.load(Ordering::SeqCst), 0);
        assert!(registry.probed_capabilities("same").is_some());
    }

    #[tokio::test]
    async fn duplicate_request_id_is_invalid_request_when_idle_and_when_capacity_is_full() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());
        let registry = build_registry(&work, &["a", "b", "list"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 1,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 1,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        // Idle duplicate: second request with the active id is rejected as
        // invalid_request and leaves the original cancellation handle intact.
        let launch_gate = control.block_launch("a");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_dup_idle", "a", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| {
            m.active_checks == 1 && m.active_requests == 1
        })
        .await;
        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_dup_idle", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let duplicate = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("duplicate response timeout")
                .expect("duplicate response"),
        );
        assert!(!duplicate.ok);
        assert_eq!(duplicate.error.as_deref(), Some("invalid_request"));
        assert_eq!(duplicate.request_id, "req_dup_idle");
        assert!(coordinator.cancel_request("req_dup_idle"));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 0 && m.active_requests == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        assert_eq!(control.launch_count("a"), 1);

        // Capacity-full duplicate: fill both check admit slots with two
        // different active requests, then repeat one id. It must still report
        // invalid_request (not concurrency_limit_exceeded), and the original
        // cancel handle must cancel only that original request.
        control.clear_launch_gate("a");
        let launch_gate_a = control.block_launch("a");
        let launch_gate_b = control.block_launch("b");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_full_first", "a", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate_a.wait_entered().await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_full_second", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        wait_metrics(&coordinator, |m| {
            m.active_checks == 2 && m.active_requests == 2
        })
        .await;
        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_full_first", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let duplicate = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("full duplicate response timeout")
                .expect("full duplicate response"),
        );
        assert!(!duplicate.ok);
        assert_eq!(duplicate.error.as_deref(), Some("invalid_request"));
        assert_eq!(duplicate.request_id, "req_full_first");
        assert!(coordinator.cancel_request("req_full_first"));
        launch_gate_b.wait_entered().await;
        wait_metrics(&coordinator, |m| {
            m.active_requests == 1 && m.active_checks == 1
        })
        .await;
        // The middle queued request is still cancellable and drains.
        assert!(coordinator.cancel_request("req_full_second"));
        wait_metrics(&coordinator, |m| {
            m.active_requests == 0 && m.active_checks == 0
        })
        .await;
        join_tasks(&mut tasks).await;

        // List lane duplicate/full: occupy the single list admission slot and
        // repeat its id synchronously before any task runs. Outbound capacity
        // 2 with one prefilled frame lets the duplicate rejection enter the
        // remaining slot for category inspection.
        let (blocked_outbound, mut blocked_rx) = mpsc::channel(2);
        blocked_outbound
            .try_send(Message::Text("busy".into()))
            .expect("prefill blocked outbound");
        let mut tasks = JoinSet::new();
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            list_request("req_list_dup"),
            blocked_outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        assert_eq!(coordinator.metrics().active_lists, 1);
        assert_eq!(coordinator.metrics().active_requests, 1);
        assert!(!coordinator.dispatch(
            Arc::clone(&registry),
            list_request("req_list_dup"),
            blocked_outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let busy = timeout(Duration::from_secs(1), blocked_rx.recv())
            .await
            .expect("busy response timeout")
            .expect("busy response");
        assert_eq!(busy, Message::Text("busy".into()));
        let duplicate = parse_message(
            timeout(Duration::from_secs(1), blocked_rx.recv())
                .await
                .expect("list duplicate response timeout")
                .expect("list duplicate response"),
        );
        assert!(!duplicate.ok);
        assert_eq!(duplicate.error.as_deref(), Some("invalid_request"));
        assert!(coordinator.cancel_request("req_list_dup"));
        wait_metrics(&coordinator, |m| {
            m.active_lists == 0 && m.active_requests == 0
        })
        .await;
        join_tasks(&mut tasks).await;
        let snapshot = coordinator.available_permits();
        assert_eq!(snapshot.check_admit_available, 2);
        assert_eq!(snapshot.check_exec_available, 1);
        assert_eq!(snapshot.list_admit_available, 1);
        assert_eq!(snapshot.instance_admit_available, vec![4, 4, 4]);
    }

    #[tokio::test]
    async fn queue_and_exec_permit_wait_timeouts_query_failed_without_clearing_capabilities() {
        let work = TempDir::new().unwrap();
        let directory = dir_text(&work);
        let control = Arc::new(ControlledControl::default());

        // Waiting same-instance FIFO turn timeout (instance lock/eligibility).
        let registry = build_registry(&work, &["same"], Arc::clone(&control));
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);

        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_prefill_same", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let prefill = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("prefill timeout")
                .expect("prefill response"),
        );
        assert!(prefill.ok);
        assert!(registry.probed_capabilities("same").is_some());
        join_tasks(&mut tasks).await;
        assert_eq!(control.shutdown_calls.load(Ordering::SeqCst), 0);

        let probe_gate = control.block_probe("same");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_hold_same", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        probe_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.running_checks == 1).await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_wait_fifo_timeout", "same", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_millis(60),
            &mut tasks,
        ));
        let timed_out = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("queue timeout response timeout")
                .expect("queue timeout response"),
        );
        assert_eq!(timed_out.request_id, "req_wait_fifo_timeout");
        assert_eq!(timed_out.error.as_deref(), Some("query_failed"));
        assert!(
            registry.probed_capabilities("same").is_some(),
            "queued timeout must preserve confirmed capabilities"
        );
        assert_eq!(
            control.shutdown_calls.load(Ordering::SeqCst),
            0,
            "queued timeout must not shutdown another request's adapter"
        );
        probe_gate.release();
        let held = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("held response timeout")
                .expect("held response"),
        );
        assert!(held.ok);
        join_tasks(&mut tasks).await;
        assert_default_probe_permits_restored(&coordinator);

        // Waiting exec-permit timeout on a different instance (exec=1).
        let registry = build_registry(&work, &["a", "b"], Arc::clone(&control));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 12,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_prefill_b", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        let prefill = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("prefill b timeout")
                .expect("prefill b response"),
        );
        assert!(prefill.ok);
        assert!(registry.probed_capabilities("b").is_some());
        join_tasks(&mut tasks).await;
        let shutdown_before = control.shutdown_calls.load(Ordering::SeqCst);

        let launch_gate = control.block_launch("a");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_hold_exec", "a", &directory),
            outbound.clone(),
            conn_rx.clone(),
            deadline,
            &mut tasks,
        ));
        launch_gate.wait_entered().await;
        wait_metrics(&coordinator, |m| m.running_checks == 1).await;
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_wait_exec_timeout", "b", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_millis(60),
            &mut tasks,
        ));
        let timed_out = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("exec timeout response timeout")
                .expect("exec timeout response"),
        );
        assert_eq!(timed_out.request_id, "req_wait_exec_timeout");
        assert_eq!(timed_out.error.as_deref(), Some("query_failed"));
        assert!(
            registry.probed_capabilities("b").is_some(),
            "waiting exec timeout must preserve instance capabilities"
        );
        assert_eq!(
            control.shutdown_calls.load(Ordering::SeqCst),
            shutdown_before,
            "waiting exec timeout must not shutdown healthy cached adapter"
        );
        launch_gate.release();
        let held = parse_message(
            timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("held exec response timeout")
                .expect("held exec response"),
        );
        assert!(held.ok, "{held:?}");
        join_tasks(&mut tasks).await;
        let snapshot = coordinator.available_permits();
        assert_eq!(snapshot.check_admit_available, 13);
        assert_eq!(snapshot.check_exec_available, 1);
        assert_eq!(snapshot.list_admit_available, 4);
        assert_eq!(snapshot.instance_admit_available, vec![4, 4]);
    }

    mod codex_probe_cancellation_tests {
        use super::*;
        use clowder_daemon::adapter::{
            AdapterDirectoryProbe, AdapterFactory, AdapterFuture, AdapterLaunchRequest,
            AdapterRegistry, AdapterTurn, AgentAdapter, BoundedStdioProcess,
            ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateOutcome,
            SessionCreateRequest, StdioShutdownPolicy, StdioWritePolicy, TurnRequest,
            begin_process_signal_audit_for_test, take_process_signal_audit_for_test,
        };
        use clowder_daemon::codex::{
            CodexAdapter, CodexInstanceConfig, CodexStubFactory,
            configure_version_check_cleanup_thread_failure_for_test,
            configure_version_check_publish_delay_for_test,
            configure_version_check_worker_delay_for_test,
        };
        use clowder_daemon::opencode::{
            AdapterError, FormDetail, PermissionDecision, PermissionRequest, TurnResult,
        };
        use clowder_daemon::targets::{
            ConfigSource, ConfigSourceKind, InstanceDef, TargetProbeCoordinator, TargetRegistry,
        };
        use clowder_protocol::{TARGET_ACTION_CHECK_DIRECTORY, TARGET_REQUEST_TYPE, TargetRequest};
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::{mpsc, watch};
        use tokio::task::JoinSet;
        use tokio::time::{Instant, timeout};

        fn codex_def(work: &TempDir, id: &str, script: &Path) -> (InstanceDef, PathBuf) {
            let canonical_root = std::fs::canonicalize(work.path()).unwrap();
            let root = canonical_root.join(format!("codex-root-{id}"));
            std::fs::create_dir_all(&root).unwrap();
            let auth_dir = canonical_root.join("codex-auth");
            std::fs::create_dir_all(&auth_dir).unwrap();
            let auth_json = auth_dir.join("auth.json");
            std::fs::write(&auth_json, "{\"token\":\"fixture\"}").unwrap();
            let auth_json = std::fs::canonicalize(&auth_json).unwrap();
            let script = std::fs::canonicalize(script).unwrap();
            let def = InstanceDef {
                id: id.to_owned(),
                tool: "codex".to_owned(),
                binary: script,
                args: Vec::new(),
                env_allowlist: Vec::new(),
                config_sources: vec![ConfigSource {
                    kind: ConfigSourceKind::CodexAuthReadOnlyMount,
                    path: Some(auth_json.clone()),
                    endpoint: None,
                }],
                root: root.clone(),
                allowed_directories: vec![canonical_root.clone()],
                allowed_git_metadata_roots: Vec::new(),
                system_account: Some(effective_account()),
            };
            (def, auth_json)
        }

        fn codex_request(id: &str, instance: &str, directory: &str) -> TargetRequest {
            TargetRequest {
                message_type: TARGET_REQUEST_TYPE.into(),
                request_id: id.into(),
                environment_id: "env_pair".into(),
                action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                instance_id: Some(instance.into()),
                directory: Some(directory.into()),
                expected_system_account: Some(effective_account()),
            }
        }

        fn write_script(path: &Path, body: &str) {
            // Keep writable script descriptors out of the test process. Concurrent
            // forks can inherit them until exec and cause ETXTBSY on probe launch.
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
                .arg(body)
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success(), "writing probe fixture failed: {status}");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        async fn wait_for_file(path: &Path, what: &str) -> String {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(text) = std::fs::read_to_string(path)
                    && !text.trim().is_empty()
                {
                    return text;
                }
                assert!(Instant::now() < deadline, "timeout waiting for {what}");
                tokio::task::yield_now().await;
            }
        }

        async fn wait_process_gone(pid: i32, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while process_alive(pid) {
                assert!(Instant::now() < deadline, "{what}: pid {pid} survived");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        async fn wait_metrics(
            coordinator: &TargetProbeCoordinator,
            mut predicate: impl FnMut(clowder_daemon::targets::TargetProbeMetricsSnapshot) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let snapshot = coordinator.metrics();
                if predicate(snapshot) {
                    return;
                }
                assert!(Instant::now() < deadline, "metrics timeout: {snapshot:?}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        async fn join_tasks(tasks: &mut JoinSet<()>) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !tasks.is_empty() {
                let next = timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    tasks.join_next(),
                )
                .await
                .expect("codex task join timeout");
                match next {
                    Some(Ok(())) => {}
                    Some(Err(error)) => panic!("codex probe task failed: {error:?}"),
                    None => break,
                }
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn production_codex_version_cancel_during_pid_publish_window_holds_exec_budget_until_reaped()
         {
            struct DelayReset {
                paths: Vec<std::path::PathBuf>,
            }
            impl Drop for DelayReset {
                fn drop(&mut self) {
                    for path in &self.paths {
                        configure_version_check_publish_delay_for_test(path, 0);
                    }
                }
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("version-a.pid");
            let pid_b = work.path().join("version-b.pid");
            let script_a = work.path().join("fake-codex-a.sh");
            let script_b = work.path().join("fake-codex-b.sh");
            write_script(
                &script_a,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_a.display()
                ),
            );
            write_script(
                &script_b,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_b.display()
                ),
            );
            configure_version_check_publish_delay_for_test(&script_a, 800);
            configure_version_check_publish_delay_for_test(&script_b, 800);
            let _reset = DelayReset {
                paths: vec![script_a.clone(), script_b.clone()],
            };
            let (def_a, _) = codex_def(&work, "codex-a", &script_a);
            let (def_b, _) = codex_def(&work, "codex-b", &script_b);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_b])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_publish_a", "codex-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            // The child is spawned but its PID is not published to the worker
            // control yet (the controlled delay holds the publish window).
            let pid_a_value: i32 = wait_for_file(&pid_a, "version-a pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(process_alive(pid_a_value));
            assert!(coordinator.cancel_request("req_publish_a"));
            // Second request admitted at execution cap=1 must wait until the
            // first worker has stopped and reaped its child.
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_publish_b", "codex-b", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                process_alive(pid_a_value),
                "first version child should still be in the publish window"
            );
            assert!(
                !pid_b.exists(),
                "next probe started before the cancelled worker converged"
            );
            wait_process_gone(pid_a_value, "cancelled publish-window child").await;
            let pid_b_value: i32 = wait_for_file(&pid_b, "version-b pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(!process_alive(pid_a_value));
            assert!(process_alive(pid_b_value));
            assert!(coordinator.cancel_request("req_publish_b"));
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            assert!(tasks.is_empty());
            wait_process_gone(pid_b_value, "second cancelled publish-window child").await;
            assert!(rx.try_recv().is_err());
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_admit_available, 3, "{permits:?}");
            assert_eq!(permits.check_exec_available, 1, "{permits:?}");
            assert_eq!(permits.list_admit_available, 4, "{permits:?}");
            assert_eq!(permits.instance_admit_available, vec![4, 4]);
            assert_eq!(permits.max_probe_tasks, 7);
        }

        #[tokio::test]
        async fn production_codex_slow_version_cancel_reaps_child_and_restores_budget() {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_file = work.path().join("slow-version.pid");
            let script = work.path().join("fake-codex-slow-version.sh");
            write_script(
                &script,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\necho 'codex-cli 0.179.0' >/dev/null\nexec sleep 30\n",
                    pid_file.display()
                ),
            );
            let (def, _) = codex_def(&work, "codex-slow", &script);
            // Production factory sanity: CodexStubFactory is a real available factory.
            let factory = CodexStubFactory;
            assert_eq!(factory.tool_id(), "codex");
            assert_eq!(factory.process_policy(), ProcessLifecyclePolicy::PerSession);
            assert!(factory.is_available(&def));
            assert_eq!(
                AdapterRegistry::with_builtin_tools()
                    .get("codex")
                    .unwrap()
                    .tool_id(),
                "codex"
            );
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            for round in 0..3 {
                let _ = std::fs::remove_file(&pid_file);
                let request_id = format!("req_codex_slow_{round}");
                assert!(coordinator.dispatch(
                    Arc::clone(&registry),
                    codex_request(&request_id, "codex-slow", &directory),
                    outbound.clone(),
                    conn_rx.clone(),
                    Instant::now() + Duration::from_secs(5),
                    &mut tasks,
                ));
                let pid_text = wait_for_file(&pid_file, "slow version pid").await;
                let pid: i32 = pid_text.trim().parse().unwrap();
                assert!(
                    process_alive(pid),
                    "round {round}: version child must be live"
                );
                wait_metrics(&coordinator, |m| {
                    m.active_requests == 1 && m.running_checks == 1
                })
                .await;
                assert!(coordinator.cancel_request(&request_id));
                tokio::time::sleep(Duration::from_millis(20)).await;
                wait_metrics(&coordinator, |m| {
                    m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
                })
                .await;
                join_tasks(&mut tasks).await;
                assert!(tasks.is_empty());
                wait_process_gone(pid, "cancelled codex --version child").await;
                assert!(rx.try_recv().is_err(), "cancelled probe must not respond");
                let permits = coordinator.available_permits();
                assert_eq!(permits.check_admit_available, 16, "{permits:?}");
                assert_eq!(permits.check_exec_available, 4, "{permits:?}");
                assert_eq!(permits.list_admit_available, 4, "{permits:?}");
                assert_eq!(permits.instance_admit_available, vec![4]);
                assert_eq!(coordinator.metrics().rejected_total, 0);
            }
        }

        #[tokio::test]
        async fn production_codex_stopped_stdin_repeated_cancel_keeps_list_responsive_and_evicts_dead_adapter()
         {
            fn process_dead(pid: i32) -> bool {
                match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Err(_) => true,
                    Ok(stat) => stat
                        .rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                        .is_some_and(|state| state == "Z" || state == "X"),
                }
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let launch_log = work.path().join("codex-app-server-launches.log");
            let ready_file = work.path().join("codex-app-server-ready.pid");
            let script = work.path().join("fake-codex-stop-reading.py");
            let script_body = r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
LAUNCH_LOG = __LAUNCH_LOG__
READY_FILE = __READY_FILE__
with open(LAUNCH_LOG, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(os.path.join(os.path.dirname(LAUNCH_LOG), 'pipe-size'), 'w', encoding='utf-8') as handle:
    handle.write(str(fcntl.fcntl(0, 1032)))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {'codexHome': os.environ.get('CODEX_HOME', '')}})
    elif method == 'initialized':
        with open(READY_FILE, 'w', encoding='utf-8') as handle:
            handle.write(str(os.getpid()))
        break
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'unknown'}})
# Handshake complete: stop reading stdin entirely so repeated cancelled
# probe writes fill the bounded pipe.
time.sleep(120)
"#
            .replace("__LAUNCH_LOG__", &format!("{:?}", launch_log.display().to_string()))
            .replace("__READY_FILE__", &format!("{:?}", ready_file.display().to_string()));
            write_script(&script, &script_body);
            let (def, _) = codex_def(&work, "codex-stop", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(clowder_daemon::targets::TargetProbeCoordinator::new(
                registry.instance_count(),
            ));
            let (outbound, mut rx) = mpsc::channel(64);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            let launch_count = || -> usize {
                std::fs::read_to_string(&launch_log)
                    .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
                    .unwrap_or(0)
            };
            let latest_launch = || -> Option<i32> {
                std::fs::read_to_string(&launch_log).ok().and_then(|text| {
                    text.lines()
                        .last()
                        .and_then(|line| line.trim().parse().ok())
                })
            };
            let ready_pid = || -> Option<i32> {
                std::fs::read_to_string(&ready_file)
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
            };

            let mut launches_seen = 0usize;
            let mut expect_new_launch = false;
            let mut evicted_pid: Option<i32> = None;
            for round in 0..200 {
                let request_id = format!("req_stop_stdin_{round}");
                assert!(coordinator.dispatch(
                    Arc::clone(&registry),
                    codex_request(&request_id, "codex-stop", &directory),
                    outbound.clone(),
                    conn_rx.clone(),
                    Instant::now() + Duration::from_secs(5),
                    &mut tasks,
                ));
                // Wait for the app-server handshake. When the previous adapter
                // was evicted, require seeing its replacement launch.
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let launches = launch_count();
                    let ready = ready_pid();
                    let ready_for_latest = latest_launch().is_some() && ready == latest_launch();
                    let advanced = !expect_new_launch || launches > launches_seen;
                    if ready_for_latest && advanced {
                        launches_seen = launches;
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "codex handshake timeout (launches={launches}, expected_new={expect_new_launch})"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let current_pid = latest_launch().unwrap();
                expect_new_launch = false;
                let pipe_size: usize = std::fs::read_to_string(work.path().join("pipe-size"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                assert_eq!(pipe_size, 4096, "test child pipe size not shrunk");
                // Let the probe write its model/list request (blocking once
                // the non-reading child's 4 KiB stdin pipe is full).
                tokio::time::sleep(Duration::from_millis(5)).await;
                let list_id = format!("req_stop_stdin_list_{round}");
                assert!(coordinator.dispatch(
                    Arc::clone(&registry),
                    list_request(&list_id),
                    outbound.clone(),
                    conn_rx.clone(),
                    Instant::now() + Duration::from_secs(5),
                    &mut tasks,
                ));
                let mut list_response = None;
                let list_deadline = Instant::now() + Duration::from_millis(500);
                while Instant::now() < list_deadline {
                    match timeout(Duration::from_millis(250), rx.recv()).await {
                        Ok(Some(message)) => {
                            let response = parse_message(message);
                            if response.request_id == list_id {
                                list_response = Some(response);
                                break;
                            }
                            panic!(
                                "probe response must not complete while cancelled: {response:?}"
                            );
                        }
                        Ok(None) => panic!("outbound channel closed"),
                        Err(_) => {}
                    }
                }
                let list_response = list_response
                    .expect("list_instances must stay responsive during blocked probe write");
                assert!(list_response.ok, "{list_response:?}");
                assert!(
                    list_response
                        .instances
                        .iter()
                        .any(|item| item.id == "codex-stop")
                );
                assert!(coordinator.cancel_request(&request_id));
                tokio::time::sleep(Duration::from_millis(30)).await;
                wait_metrics(&coordinator, |m| {
                    m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
                })
                .await;
                if process_dead(current_pid) {
                    evicted_pid = Some(current_pid);
                    expect_new_launch = true;
                }
                if let Some(pid) = evicted_pid {
                    // The blocked-write adapter was evicted; verify the next
                    // probe launched a fresh app-server and is usable.
                    if !expect_new_launch && current_pid != pid {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
            assert!(
                evicted_pid.is_some(),
                "blocked stdin write never evicted the stopped-reading adapter"
            );
            assert!(
                launch_count() >= 2,
                "evicted adapter was not replaced by a fresh launch"
            );
            assert!(rx.try_recv().is_err());
            join_tasks(&mut tasks).await;
            assert!(tasks.is_empty());
            registry.shutdown_shared().await;
            if let Ok(text) = std::fs::read_to_string(&launch_log) {
                for line in text.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        wait_process_gone(pid, "stopped codex app-server").await;
                    }
                }
            }
        }

        async fn recv_target_response(
            rx: &mut mpsc::Receiver<tokio_tungstenite::tungstenite::Message>,
            expected_id: &str,
            what: &str,
            within: Duration,
        ) -> TargetResponse {
            let deadline = Instant::now() + within;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "timeout waiting for {what}");
                match timeout(remaining, rx.recv()).await {
                    Ok(Some(message)) => {
                        let response: TargetResponse = match message {
                            tokio_tungstenite::tungstenite::Message::Text(text) => {
                                serde_json::from_str(text.as_str()).unwrap()
                            }
                            other => panic!("expected text response, got {other:?}"),
                        };
                        if response.request_id == expected_id {
                            return response;
                        }
                    }
                    Ok(None) => panic!("outbound closed while waiting for {what}"),
                    Err(_) => panic!("timeout waiting for {what}"),
                }
            }
        }

        fn opencode_def(work: &TempDir, id: &str, script: &Path) -> InstanceDef {
            let canonical_root = std::fs::canonicalize(work.path()).unwrap();
            let root = canonical_root.join(format!("opencode-root-{id}"));
            std::fs::create_dir_all(&root).unwrap();
            let root = std::fs::canonicalize(&root).unwrap();
            InstanceDef {
                id: id.to_owned(),
                tool: "opencode".to_owned(),
                binary: std::fs::canonicalize(script).unwrap(),
                args: Vec::new(),
                env_allowlist: Vec::new(),
                config_sources: Vec::new(),
                root,
                allowed_directories: vec![canonical_root],
                allowed_git_metadata_roots: Vec::new(),
                system_account: Some(effective_account()),
            }
        }

        fn list_request(id: &str) -> TargetRequest {
            TargetRequest {
                message_type: TARGET_REQUEST_TYPE.into(),
                request_id: id.into(),
                environment_id: "env_pair".into(),
                action: clowder_protocol::TARGET_ACTION_LIST_INSTANCES.into(),
                instance_id: None,
                directory: None,
                expected_system_account: Some(effective_account()),
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn single_thread_version_publish_cancel_keeps_list_and_independent_permit_instance_responsive()
         {
            struct DelayReset {
                path: std::path::PathBuf,
            }
            impl Drop for DelayReset {
                fn drop(&mut self) {
                    configure_version_check_publish_delay_for_test(&self.path, 0);
                }
            }
            let work = TempDir::new().unwrap();
            let fake = start_fake().await;
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("st-publish-a.pid");
            let script_a = work.path().join("st-publish-a.sh");
            write_script(
                &script_a,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_a.display()
                ),
            );
            configure_version_check_publish_delay_for_test(&script_a, 900);
            let _reset = DelayReset {
                path: script_a.clone(),
            };
            let fast_script = work.path().join("st-fast.sh");
            write_script(
                &fast_script,
                &format!(
                    "#!/bin/sh\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
                    fake.base_url()
                ),
            );
            let (def_a, _) = codex_def(&work, "codex-a", &script_a);
            let def_fast = opencode_def(&work, "fast", &fast_script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_fast])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 2,
                max_queued_checks: 4,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_publish_a", "codex-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            let pid_a_value: i32 = wait_for_file(&pid_a, "st publish pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(process_alive(pid_a_value));
            let cancel_started = Instant::now();
            assert!(coordinator.cancel_request("req_st_publish_a"));
            tokio::task::yield_now().await;
            assert!(
                cancel_started.elapsed() < Duration::from_millis(400),
                "cancellation handling itself blocked the single-thread runtime: {:?}",
                cancel_started.elapsed()
            );

            // The single-thread runtime must stay responsive while the
            // cancelled worker is still inside its PID-publish delay: the
            // independent list lane and a second instance with its own
            // execution permit both answer before the old child converges.
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request("req_st_publish_list"),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let list_started = Instant::now();
            let listed = recv_target_response(
                &mut rx,
                "req_st_publish_list",
                "single-thread list during publish cancel",
                Duration::from_millis(400),
            )
            .await;
            assert!(listed.ok, "{listed:?}");
            assert!(
                list_started.elapsed() < Duration::from_millis(400),
                "list waited for cancelled version worker"
            );
            assert!(
                process_alive(pid_a_value),
                "old version child should still be in the publish window"
            );

            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_publish_fast", "fast", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let fast_started = Instant::now();
            let fast = recv_target_response(
                &mut rx,
                "req_st_publish_fast",
                "independent instance during publish cancel",
                Duration::from_millis(600),
            )
            .await;
            assert!(fast.ok, "{fast:?}");
            assert!(
                fast_started.elapsed() < Duration::from_millis(600),
                "independent instance waited for cancelled version worker"
            );
            assert!(process_alive(pid_a_value));

            wait_process_gone(pid_a_value, "single-thread cancelled publish child").await;
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            assert!(tasks.is_empty());
            assert!(rx.try_recv().is_err(), "cancelled probe must not respond");
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_admit_available, 6, "{permits:?}");
            assert_eq!(permits.check_exec_available, 2, "{permits:?}");
            assert_eq!(permits.list_admit_available, 4, "{permits:?}");
            assert_eq!(permits.instance_admit_available, vec![4, 4]);
            let _ = fake;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn single_thread_version_publish_cancel_exec_cap_one_holds_next_probe_until_worker_reap()
         {
            struct DelayReset {
                path: std::path::PathBuf,
            }
            impl Drop for DelayReset {
                fn drop(&mut self) {
                    configure_version_check_publish_delay_for_test(&self.path, 0);
                }
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("st-cap1-a.pid");
            let pid_b = work.path().join("st-cap1-b.pid");
            let script_a = work.path().join("st-cap1-a.sh");
            let script_b = work.path().join("st-cap1-b.sh");
            write_script(
                &script_a,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_a.display()
                ),
            );
            configure_version_check_publish_delay_for_test(&script_a, 900);
            let _reset = DelayReset {
                path: script_a.clone(),
            };
            write_script(
                &script_b,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_b.display()
                ),
            );
            let (def_a, _) = codex_def(&work, "codex-a", &script_a);
            let (def_b, _) = codex_def(&work, "codex-b", &script_b);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_b])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_cap1_a", "codex-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            let pid_a_value: i32 = wait_for_file(&pid_a, "st cap1 a pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(process_alive(pid_a_value));
            assert!(coordinator.cancel_request("req_st_cap1_a"));
            tokio::task::yield_now().await;
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_cap1_b", "codex-b", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                process_alive(pid_a_value),
                "old child still inside publish delay"
            );
            assert!(
                !pid_b.exists(),
                "exec cap 1 next probe started before old worker converged"
            );
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request("req_st_cap1_list"),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let listed = recv_target_response(
                &mut rx,
                "req_st_cap1_list",
                "list during cap1 publish cancel",
                Duration::from_millis(400),
            )
            .await;
            assert!(listed.ok, "{listed:?}");
            assert!(process_alive(pid_a_value));
            wait_process_gone(pid_a_value, "cap1 old publish child").await;
            let pid_b_value: i32 = wait_for_file(&pid_b, "st cap1 b pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(process_alive(pid_b_value));
            assert!(coordinator.cancel_request("req_st_cap1_b"));
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            wait_process_gone(pid_b_value, "cap1 b child").await;
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_st_cap1_a");
                assert_ne!(response.request_id, "req_st_cap1_b");
            }
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_admit_available, 3, "{permits:?}");
            assert_eq!(permits.check_exec_available, 1, "{permits:?}");
            assert_eq!(permits.instance_admit_available, vec![4, 4]);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn single_thread_cancelled_not_yet_started_version_worker_completes_without_late_result()
         {
            struct DelayReset {
                path: std::path::PathBuf,
            }
            impl Drop for DelayReset {
                fn drop(&mut self) {
                    configure_version_check_worker_delay_for_test(&self.path, 0);
                }
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("st-worker-a.pid");
            let pid_b = work.path().join("st-worker-b.pid");
            let app_a = work.path().join("st-worker-a-launched");
            let script_a = work.path().join("st-worker-a.sh");
            let script_b = work.path().join("st-worker-b.sh");
            write_script(
                &script_a,
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo $$ > '{}'; exit 1; fi\necho launched > '{}'\nexec sleep 30\n",
                    pid_a.display(),
                    app_a.display()
                ),
            );
            write_script(
                &script_b,
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                    pid_b.display()
                ),
            );
            let running = configure_version_check_worker_delay_for_test(&script_a, 700);
            let _reset = DelayReset {
                path: script_a.clone(),
            };
            let (def_a, _) = codex_def(&work, "codex-a", &script_a);
            let (def_b, _) = codex_def(&work, "codex-b", &script_b);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_b])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_worker_a", "codex-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            wait_metrics(&coordinator, |m| {
                m.active_requests == 1 && m.running_checks == 1
            })
            .await;
            timeout(Duration::from_secs(3), running.notified())
                .await
                .expect("version worker never claimed the job");
            let started = Instant::now();
            assert!(coordinator.cancel_request("req_st_worker_a"));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_st_worker_b", "codex-b", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request("req_st_worker_list"),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let listed = recv_target_response(
                &mut rx,
                "req_st_worker_list",
                "list during worker-start cancel",
                Duration::from_millis(400),
            )
            .await;
            assert!(listed.ok, "{listed:?}");
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                !pid_a.exists(),
                "cancelled worker spawned a version child after cancellation"
            );
            assert!(
                !pid_b.exists(),
                "next probe bypassed old worker convergence"
            );
            let pid_b_value: i32 = wait_for_file(&pid_b, "st worker b pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(500),
                "exec cap 1 next probe started before cancelled worker finished: {:?}",
                started.elapsed()
            );
            assert!(!pid_a.exists(), "cancelled worker produced a late child");
            assert!(!app_a.exists(), "cancelled worker launched an app-server");
            assert!(process_alive(pid_b_value));
            assert!(coordinator.cancel_request("req_st_worker_b"));
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            wait_process_gone(pid_b_value, "worker-start b child").await;
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_st_worker_a");
                assert_ne!(response.request_id, "req_st_worker_b");
            }
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_admit_available, 3, "{permits:?}");
            assert_eq!(permits.check_exec_available, 1, "{permits:?}");
            assert_eq!(permits.instance_admit_available, vec![4, 4]);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn single_thread_cancel_during_initialization_error_shutdown_keeps_runtime_responsive_and_holds_budget()
         {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("init-err-a.pid");
            let eof_marker = work.path().join("init-err-eof-marker");
            let pid_b = work.path().join("init-err-b.pid");
            let script_a = work.path().join("init-err-a.py");
            write_script(
                &script_a,
                &format!(
                    r#"#!/usr/bin/python3
import json, os, signal, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    if message.get('method') == 'initialize':
        sys.stdout.write(json.dumps({{'jsonrpc': '2.0', 'id': message.get('id'), 'error': {{'code': -32601, 'message': 'no'}}}}) + "\n")
        sys.stdout.flush()
        break
signal.signal(signal.SIGTERM, signal.SIG_IGN)
sys.stdin.read()
with open({marker:?}, 'w', encoding='utf-8') as handle:
    handle.write('eof-seen')
while True:
    time.sleep(1)
"#,
                    pid = pid_a.display().to_string(),
                    marker = eof_marker.display().to_string()
                ),
            );
            let script_b = work.path().join("init-err-b.py");
            write_script(
                &script_b,
                &format!(
                    r#"#!/usr/bin/python3
import json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'data': [{{'id': 'gpt-5', 'displayName': 'GPT-5', 'supportedReasoningEfforts': [{{'reasoningEffort': 'high'}}]}}]}}}})
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
"#,
                    pid = pid_b.display().to_string()
                ),
            );
            let (def_a, _) = codex_def(&work, "codex-a", &script_a);
            let (def_b, _) = codex_def(&work, "codex-b", &script_b);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_b])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_init_err_a", "codex-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let pid_a_value: i32 = wait_for_file(&pid_a, "init error pid")
                .await
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !eof_marker.exists() {
                assert!(
                    Instant::now() < deadline,
                    "initialize error shutdown EOF marker timeout"
                );
                tokio::task::yield_now().await;
            }
            assert!(process_alive(pid_a_value));
            let cancel_started = Instant::now();
            assert!(coordinator.cancel_request("req_init_err_a"));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_init_err_b", "codex-b", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request("req_init_err_list"),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let listed = recv_target_response(
                &mut rx,
                "req_init_err_list",
                "list during init-error shutdown cancel",
                Duration::from_millis(500),
            )
            .await;
            assert!(listed.ok, "{listed:?}");
            assert!(
                process_alive(pid_a_value),
                "init-error shutdown should still be in its grace window"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                !pid_b.exists(),
                "next probe started before init-error shutdown converged"
            );
            let pid_b_value: i32 = wait_for_file(&pid_b, "init error b pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(
                cancel_started.elapsed() >= Duration::from_millis(1000),
                "exec budget was released before initialization shutdown reaped: {:?}",
                cancel_started.elapsed()
            );
            assert!(!process_alive(pid_a_value));
            assert!(process_alive(pid_b_value));
            let response_b = recv_target_response(
                &mut rx,
                "req_init_err_b",
                "next probe after init-error convergence",
                Duration::from_secs(3),
            )
            .await;
            assert!(response_b.ok, "{response_b:?}");
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_init_err_a");
            }
            while !tasks.is_empty() {
                let _ = timeout(Duration::from_secs(3), tasks.join_next())
                    .await
                    .expect("init-error task join timeout");
            }
            registry.shutdown_shared().await;
            wait_process_gone(pid_b_value, "init-error b adapter").await;
        }

        #[test]
        fn production_codex_model_list_cancel_clears_pending_and_retry_succeeds() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(cancel_pending_model_lists());
        }

        async fn cancel_pending_model_lists() {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path()).unwrap();
            let serv_pid_file = work.path().join("codex-app-server.pid");
            let count_file = work.path().join("model-list-count");
            let script = work.path().join("fake-codex-model-list.py");
            let script_body = r#"#!/usr/bin/python3
import json, os, sys
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
PID_FILE = __PID_FILE__
COUNT_FILE = __COUNT_FILE__
with open(PID_FILE, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
count = 0
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({'jsonrpc':'2.0','id':mid,'result':{'codexHome':os.environ.get('CODEX_HOME','')}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        count += 1
        with open(COUNT_FILE, 'w', encoding='utf-8') as handle:
            handle.write(str(count))
        if count <= 2:
            continue
        send({'jsonrpc':'2.0','id':mid,'result':{'data':[{'id':'gpt-5','displayName':'GPT-5','supportedReasoningEfforts':[{'reasoningEffort':'high'}]}]}})
    elif mid is not None:
        send({'jsonrpc':'2.0','id':mid,'error':{'code':-32601,'message':'unknown'}})
"#
        .replace(
            "__PID_FILE__",
            &format!("{:?}", serv_pid_file.display().to_string()),
        )
        .replace(
            "__COUNT_FILE__",
            &format!("{:?}", count_file.display().to_string()),
        );
            write_script(&script, &script_body);
            let (_, auth_json) = codex_def(&work, "codex-models", &script);
            let base_root = std::fs::canonicalize(work.path()).unwrap();
            let root = base_root.join("codex-models-root");
            std::fs::create_dir_all(&root).unwrap();
            let root = std::fs::canonicalize(&root).unwrap();
            let config = CodexInstanceConfig::new(
                "codex-models",
                std::fs::canonicalize(&script).unwrap(),
                root.clone(),
                root.join("sessions").join("session-probe-models"),
                vec![base_root.clone()],
                Some(auth_json),
            );
            use clowder_daemon::adapter::{CleanupContext, CleanupScope, with_cleanup_context};
            let scope = CleanupScope::new();
            let session = config.session_root.clone();
            let adapter = with_cleanup_context(
                CleanupContext {
                    request: scope.clone(),
                    connection: CleanupScope::new(),
                },
                CodexAdapter::launch(config),
            )
            .await
            .expect("launch codex");
            let pid_text = wait_for_file(&serv_pid_file, "codex app-server pid").await;
            let pid: i32 = pid_text.trim().parse().unwrap();
            assert!(process_alive(pid));

            for round in 1..=2 {
                let _ = std::fs::remove_file(&count_file);
                let task = {
                    let adapter = Arc::clone(&adapter);
                    let directory = directory.clone();
                    tokio::spawn(async move { adapter.probe_directory(&directory).await })
                };
                let deadline = Instant::now() + Duration::from_secs(5);
                let count_text = wait_for_file(&count_file, "model/list hang marker").await;
                assert_eq!(count_text.trim(), round.to_string());
                // The child can read the frame before the sender finishes. Queue a
                // barrier on the sole blocking worker to cancel only the response
                // wait. Cancelling an in-flight write must close the connection.
                tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(|| ()))
                    .await
                    .expect("model/list send stalled")
                    .expect("send barrier failed");
                assert_eq!(adapter.client().pending_len(), 1, "round {round}");
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled(), "round {round}");
                assert_eq!(
                    adapter.client().pending_len(),
                    0,
                    "cancelled model/list round {round} leaked a pending entry"
                );
                assert!(process_alive(pid));
            }
            // Retry after two cancellations succeeds on the same live adapter.
            let probe = adapter
                .probe_directory(&directory)
                .await
                .expect("retry probe succeeds");
            assert!(
                probe
                    .models
                    .iter()
                    .any(|model| model.id == "gpt-5" && model.enabled),
                "retry must return model catalog: {probe:?}"
            );
            assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "3");
            assert_eq!(adapter.client().pending_len(), 0);
            assert!(process_alive(pid));
            adapter.shutdown().await;
            assert_cleanup_complete(&scope, "codex_shutdown", pid, &session).await;
            wait_process_gone(pid, "codex app-server after shutdown").await;
            assert_eq!(adapter.client().pending_len(), 0);
        }

        async fn assert_cleanup_complete(
            scope: &clowder_daemon::adapter::CleanupScope,
            context: &str,
            pid: i32,
            session: &Path,
        ) {
            let outcomes = timeout(Duration::from_secs(3), scope.wait_all())
                .await
                .expect("cleanup owner stalled");
            assert!(
                outcomes.iter().any(|o| o.context == context),
                "{outcomes:?}"
            );
            assert!(outcomes.iter().all(|o| !o.failed && o.residual == 0));
            assert!(!process_alive(pid), "completion published before reap");
            assert!(
                !session.exists(),
                "completion published before directory cleanup"
            );
        }

        async fn wait_reader_thread_gone(name: &str, what: &str) {
            wait_reader_count(name, 0, what).await;
        }

        async fn wait_reader_count(name: &str, expected: usize, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let mut active = 0;
                for task in std::fs::read_dir("/proc/self/task").expect("list reader threads") {
                    let path = task.unwrap().path().join("comm");
                    match std::fs::read_to_string(path) {
                        Ok(comm) => active += usize::from(comm.trim() == name),
                        // A task can exit before open (ENOENT) or before read (ESRCH).
                        Err(err)
                            if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
                        {
                            continue;
                        }
                        Err(err) => panic!("read thread name: {err}"),
                    }
                }
                if active == expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{what}: expected {expected} {name} threads, found {active}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        fn live_process(pid: i32) -> bool {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => false,
                Ok(stat) => stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .is_some_and(|state| state != "Z" && state != "X"),
            }
        }

        #[tokio::test]
        async fn codex_cancel_pending_initialize_cleans_session_and_pid() {
            let work = TempDir::new().unwrap();
            let script = work.path().join("pending.py");
            let pid_file = work.path().join("pending");
            write_script(
                &script,
                &format!(
                    r#"#!/usr/bin/python3
import os,sys,time
if '--version' in sys.argv:
    print('codex-cli 0.179.0')
    sys.exit()
sys.stdin.readline()
open({pid_file:?},'w').write(str(os.getpid())+'\n'+os.getcwd())
time.sleep(10)
"#
                ),
            );
            let (def, _) = codex_def(&work, "init", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(TargetProbeCoordinator::new(1));
            let (tx, mut rx) = mpsc::channel(4);
            let (_conn, connection) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                registry.clone(),
                codex_request("init", "init", work.path().to_str().unwrap()),
                tx,
                connection,
                Instant::now() + Duration::from_secs(9),
                &mut tasks
            ));
            let info = wait_for_file(&pid_file, "initializing").await;
            let (pid, tmp) = info.split_once('\n').unwrap();
            let session = Path::new(tmp).parent().unwrap();
            assert!(session.exists());
            assert!(coordinator.cancel_request("init"));
            join_tasks(&mut tasks).await;
            assert_cleanup_complete(
                &registry.cleanup_scope(),
                "codex_launch_cancel",
                pid.parse().unwrap(),
                session,
            )
            .await;
            assert!(
                !session.exists(),
                "cancelled initialization leaked isolated directory"
            );
            assert!(!process_alive(pid.parse().unwrap()));
            assert_eq!(coordinator.available_permits().check_exec_available, 4);
            assert!(rx.try_recv().is_err());
            registry.shutdown_shared().await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn single_thread_initialized_model_list_protocol_error_cancel_holds_budget_without_blocking()
         {
            initialized_stdout_holder(false).await;
        }
        #[tokio::test]
        async fn initialized_stdout_holder_disconnect_drains_reader() {
            initialized_stdout_holder(true).await;
        }
        async fn initialized_stdout_holder(disconnect: bool) {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_a = work.path().join("init-ok-model-list-a.pid");
            let holder = work.path().join("stdout-holder");
            let eof_marker = work.path().join("init-ok-model-list-eof");
            let pid_b = work.path().join("init-ok-model-list-b.pid");
            let script_a = work.path().join("init-ok-model-list-a.py");
            write_script(
                &script_a,
                &format!(
                    r#"#!/usr/bin/python3
import json, os, signal, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        import subprocess
        child = subprocess.Popen(['sleep','10'], stdin=subprocess.DEVNULL, start_new_session=True)
        open({holder:?}, 'w').write(str(child.pid))
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'blocked'}}}})
        break
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
signal.signal(signal.SIGTERM, signal.SIG_IGN)
sys.stdin.read()
with open({marker:?}, 'w', encoding='utf-8') as handle:
    handle.write('eof-seen')
while True:
    time.sleep(1)
"#,
                    holder = holder.display().to_string(),
                    pid = pid_a.display().to_string(),
                    marker = eof_marker.display().to_string()
                ),
            );
            let script_b = work.path().join("init-ok-model-list-b.py");
            write_script(
                &script_b,
                &format!(
                    r#"#!/usr/bin/python3
import json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'data': [{{'id': 'gpt-5', 'displayName': 'GPT-5', 'supportedReasoningEfforts': [{{'reasoningEffort': 'high'}}]}}]}}}})
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
"#,
                    pid = pid_b.display().to_string()
                ),
            );
            let (def_a, _) = codex_def(&work, "codex-init-ok-a", &script_a);
            let (def_b, _) = codex_def(&work, "codex-init-ok-b", &script_b);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def_a, def_b])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(32);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_init_ok_a", "codex-init-ok-a", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let pid_a_value: i32 = wait_for_file(&pid_a, "init-ok pid")
                .await
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !eof_marker.exists() {
                assert!(
                    Instant::now() < deadline,
                    "initialized model/list error shutdown EOF marker timeout"
                );
                tokio::task::yield_now().await;
            }
            assert!(live_process(pid_a_value));
            let cancel_started = Instant::now();
            if disconnect {
                _conn_tx.send(true).unwrap();
                let drained = timeout(Duration::from_secs(4), async {
                    join_tasks(&mut tasks).await;
                    registry.shutdown_shared().await;
                })
                .await;
                let pid = wait_file_text(&holder, "holder").await;
                assert!(live_process(pid));
                wait_reader_thread_gone(&format!("clv-r-{pid_a_value}"), "disconnect").await;
                kill_descendant(pid).await;
                drained.expect("disconnect stalled by inherited stdout");

                assert!(!process_alive(pid_a_value));
                assert_eq!(coordinator.available_permits().check_exec_available, 1);
                assert!(rx.try_recv().is_err());
                return;
            }
            assert!(coordinator.cancel_request("req_init_ok_a"));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_init_ok_b", "codex-init-ok-b", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request("req_init_ok_list"),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let listed = recv_target_response(
                &mut rx,
                "req_init_ok_list",
                "list during initialized model/list protocol-error cancel",
                Duration::from_millis(500),
            )
            .await;
            assert!(listed.ok, "{listed:?}");
            assert!(
                cancel_started.elapsed() < Duration::from_millis(500),
                "initialized model/list cancel blocked the single-thread runtime: {:?}",
                cancel_started.elapsed()
            );
            assert!(
                live_process(pid_a_value),
                "initialized model/list error shutdown should still be in grace"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                !pid_b.exists(),
                "next probe started before initialized adapter shutdown reaped"
            );
            let holder_pid = wait_file_text(&holder, "holder").await;
            let completed = timeout(Duration::from_secs(4), wait_for_file(&pid_b, "B")).await;
            assert!(live_process(holder_pid));
            wait_reader_thread_gone(&format!("clv-r-{pid_a_value}"), "cancel").await;
            kill_descendant(holder_pid).await;
            completed.expect("independent stdout holder stalled permit recovery");

            let pid_b_value: i32 = wait_for_file(&pid_b, "init-ok b pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(live_process(pid_b_value));
            assert!(!live_process(pid_a_value));
            let response_b = recv_target_response(
                &mut rx,
                "req_init_ok_b",
                "next probe after initialized adapter convergence",
                Duration::from_secs(3),
            )
            .await;
            assert!(response_b.ok, "{response_b:?}");
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_init_ok_a");
            }
            join_tasks(&mut tasks).await;
            registry.shutdown_shared().await;
            wait_process_gone(pid_b_value, "init-ok b adapter").await;
        }

        #[test]
        fn version_check_queued_cancel_on_saturated_blocking_pool_releases_budget_without_launch() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(saturated_version_pool());
        }
        async fn saturated_version_pool() {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let version_marker = work.path().join("queued-version-ran");
            let app_marker = work.path().join("queued-app-launched");
            let script = work.path().join("queued-version.sh");
            write_script(
                &script,
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo ran > '{}'; echo 'codex-cli 0.179.0'; exit 0; fi\necho launched > '{}'\nexec sleep 30\n",
                    version_marker.display(),
                    app_marker.display()
                ),
            );
            let jobs = Arc::new(());
            clowder_daemon::codex::observe_version_jobs_for_test(&script, Some(jobs.clone()));
            let (def, _) = codex_def(&work, "codex-queued", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 1,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();

            let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let blocker_gate = Arc::clone(&gate);
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let (lock, cv) = &*blocker_gate;
                let released = lock.lock().unwrap();
                let _waited = cv
                    .wait_timeout_while(released, Duration::from_secs(12), |ready| !*ready)
                    .unwrap();
            });
            entered_rx.await.unwrap();
            let started = Instant::now();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("queue_timeout", "codex-queued", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(10),
                &mut tasks
            ));
            let response = recv_target_response(
                &mut rx,
                "queue_timeout",
                "version queue deadline",
                Duration::from_secs(6),
            )
            .await;
            assert!(!response.ok);
            assert!(started.elapsed() >= Duration::from_millis(4900));
            assert_eq!(coordinator.available_permits().check_exec_available, 1);
            join_tasks(&mut tasks).await;
            for _ in 0..48 {
                let before = Arc::strong_count(&jobs);
                assert!(coordinator.dispatch(
                    Arc::clone(&registry),
                    codex_request("req_queued_cancel", "codex-queued", &directory),
                    outbound.clone(),
                    conn_rx.clone(),
                    Instant::now() + Duration::from_secs(5),
                    &mut tasks,
                ));
                wait_metrics(&coordinator, |m| {
                    m.active_requests == 1 && m.running_checks == 1
                })
                .await;
                timeout(Duration::from_secs(1), async {
                    while Arc::strong_count(&jobs) <= before {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("version launch did not reach submission");
                assert!(coordinator.cancel_request("req_queued_cancel"));
                let cancel_started = Instant::now();
                wait_metrics(&coordinator, |m| {
                    m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
                })
                .await;
                assert!(
                    cancel_started.elapsed() < Duration::from_millis(600),
                    "queued version cancel waited for saturated blocking pool: {:?}",
                    cancel_started.elapsed()
                );
                assert_eq!(coordinator.available_permits().check_exec_available, 1);
                assert_eq!(coordinator.available_permits().check_admit_available, 2);
                assert!(!version_marker.exists());
                assert!(!app_marker.exists());
                join_tasks(&mut tasks).await;
            }
            clowder_daemon::codex::observe_version_jobs_for_test(&script, None);
            let retained = Arc::strong_count(&jobs) - 1;
            assert!(
                (2..=32).contains(&retained),
                "blocking queue retained {retained} cancelled jobs"
            );
            {
                let (lock, cv) = &*gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            blocker.await.unwrap();
            timeout(Duration::from_secs(1), async {
                while Arc::strong_count(&jobs) > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cancelled submissions were not reclaimed");
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(
                !version_marker.exists(),
                "queued cancelled worker still started a version child"
            );
            assert!(!app_marker.exists());
            join_tasks(&mut tasks).await;
            assert!(rx.try_recv().is_err());
            assert_eq!(coordinator.available_permits().check_exec_available, 1);
            assert_eq!(coordinator.available_permits().check_admit_available, 2);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn version_check_cleanup_thread_failure_holds_budget_until_worker_reaps() {
            struct SeamsReset {
                script: std::path::PathBuf,
            }
            impl Drop for SeamsReset {
                fn drop(&mut self) {
                    configure_version_check_publish_delay_for_test(&self.script, 0);
                    configure_version_check_cleanup_thread_failure_for_test(&self.script, false);
                }
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let pid_file = work.path().join("cleanup-fail-version.pid");
            let app_marker = work.path().join("cleanup-fail-app-launched");
            let script = work.path().join("cleanup-fail-version.sh");
            write_script(
                &script,
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo $$ > '{}'; sleep 30; echo 'codex-cli 0.179.0'; exit 0; fi\necho launched > '{}'\nexec sleep 30\n",
                    pid_file.display(),
                    app_marker.display()
                ),
            );
            configure_version_check_publish_delay_for_test(&script, 500);
            configure_version_check_cleanup_thread_failure_for_test(&script, true);
            let _reset = SeamsReset {
                script: script.clone(),
            };
            let (def, _) = codex_def(&work, "codex-cleanup-fail", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let limits = clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 1,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            };
            let coordinator = Arc::new(
                clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                    registry.instance_count(),
                    limits,
                ),
            );
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_cleanup_fail", "codex-cleanup-fail", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(6),
                &mut tasks,
            ));
            let pid: i32 = wait_for_file(&pid_file, "cleanup-fail version pid")
                .await
                .trim()
                .parse()
                .unwrap();
            assert!(live_process(pid));
            assert!(coordinator.cancel_request("req_cleanup_fail"));
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(
                live_process(pid),
                "publish-delay worker should still own the version child"
            );
            let snapshot = coordinator.metrics();
            assert_eq!(
                (snapshot.active_requests, snapshot.active_checks),
                (1, 1),
                "cleanup-thread creation failure released request budget before worker reap: {snapshot:?}"
            );
            assert_eq!(
                coordinator.available_permits().check_exec_available,
                0,
                "cleanup-thread creation failure released execution permit before worker reap"
            );
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            wait_process_gone(pid, "cleanup-fail version child").await;
            assert!(!app_marker.exists());
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_exec_available, 1, "{permits:?}");
            assert_eq!(permits.check_admit_available, 2, "{permits:?}");
            assert!(rx.try_recv().is_err());
        }

        fn version_descendant_script(
            path: &Path,
            parent_pid_file: &Path,
            child_pid_file: &Path,
            app_marker: &Path,
            start_new_session: bool,
        ) {
            let body = format!(
                r#"#!/usr/bin/python3
import os, subprocess, sys, time
if '--version' in sys.argv:
    with open({parent:?}, 'w', encoding='utf-8') as handle:
        handle.write(str(os.getpid()))
    subprocess.Popen(
        [sys.executable, '-c', 'import os,sys,time\nopen(sys.argv[1], "w").write(str(os.getpid()))\ntime.sleep(120)\n', {child:?}],
        start_new_session={new_session},
    )
    deadline = time.time() + 5
    while not os.path.exists({child:?}) and time.time() < deadline:
        time.sleep(0.01)
    sys.stdout.write('codex-cli 0.179.0\n')
    sys.stdout.flush()
    sys.exit(0)
with open({app:?}, 'w', encoding='utf-8') as handle:
    handle.write('launched')
time.sleep(120)
"#,
                new_session = if start_new_session { "True" } else { "False" },
                parent = parent_pid_file.display().to_string(),
                child = child_pid_file.display().to_string(),
                app = app_marker.display().to_string()
            );
            write_script(path, &body);
        }

        async fn wait_file_text(path: &Path, what: &str) -> i32 {
            wait_for_file(path, what).await.trim().parse().unwrap()
        }

        async fn kill_descendant(pid: i32) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while live_process(pid) {
                if Instant::now() >= deadline {
                    // Orphaned grandchild may already be reaped by init while
                    // /proc still transiently lists it; do not hang the test.
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        const VERSION_READER: &str = "clowder-vread";

        // Version readers share one name across probes. Run only this case in
        // the child so its reader cannot be confused with a parallel probe's.
        fn ran_version_case_in_child() -> bool {
            const CHILD: &str = "CLOWDER_TEST_VERSION_READER_CHILD";
            let thread = std::thread::current();
            let case = thread.name().expect("named test thread");
            if std::env::var_os(CHILD).is_some() {
                assert_eq!(std::env::var(CHILD).unwrap(), case);
                return false;
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", case])
                .env(CHILD, case)
                .output()
                .expect("run isolated version reader test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed; 0 failed"),
                "{case}: {}\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            true
        }

        #[tokio::test(flavor = "current_thread")]
        async fn version_check_reaped_child_with_stdout_descendant_cancel_never_signals_pgid_and_stops_reader()
         {
            if ran_version_case_in_child() {
                return;
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let parent_pid_file = work.path().join("ver-cancel-parent.pid");
            let child_pid_file = work.path().join("ver-cancel-child.pid");
            let app_marker = work.path().join("ver-cancel-app");
            let script = work.path().join("ver-cancel.py");
            version_descendant_script(
                &script,
                &parent_pid_file,
                &child_pid_file,
                &app_marker,
                true,
            );
            let (def, _) = codex_def(&work, "codex-ver-cancel", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(clowder_daemon::targets::TargetProbeCoordinator::new(
                registry.instance_count(),
            ));
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            let audit_start = begin_process_signal_audit_for_test();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_ver_cancel", "codex-ver-cancel", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let parent_pid = wait_file_text(&parent_pid_file, "version parent pid").await;
            let descendant_pid = wait_file_text(&child_pid_file, "version descendant pid").await;
            wait_reader_count(VERSION_READER, 1, "version stdout held open").await;
            let deadline = Instant::now() + Duration::from_secs(3);
            while live_process(parent_pid) {
                assert!(
                    Instant::now() < deadline,
                    "version parent did not exit before cancel"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(live_process(descendant_pid));
            assert!(coordinator.cancel_request("req_ver_cancel"));
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            join_tasks(&mut tasks).await;
            wait_reader_thread_gone(VERSION_READER, "cancel after version child reap").await;
            assert!(!app_marker.exists());
            assert!(!process_alive(parent_pid));
            let audit = take_process_signal_audit_for_test(audit_start);
            assert_eq!(
                audit
                    .iter()
                    .filter(|signal| signal.target.abs() == parent_pid)
                    .map(|signal| (signal.target, signal.owned))
                    .collect::<Vec<_>>(),
                vec![(-parent_pid, true)],
                "expected only the owned pre-reap group sweep"
            );
            assert!(
                live_process(descendant_pid),
                "independent-session descendant must not be killed by stale PGID signal"
            );
            kill_descendant(descendant_pid).await;
            assert!(rx.try_recv().is_err());
            registry.shutdown_shared().await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn version_check_reaped_child_with_stdout_descendant_timeout_never_signals_pgid_and_stops_reader()
         {
            if ran_version_case_in_child() {
                return;
            }
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let parent_pid_file = work.path().join("ver-timeout-parent.pid");
            let child_pid_file = work.path().join("ver-timeout-child.pid");
            let app_marker = work.path().join("ver-timeout-app");
            let script = work.path().join("ver-timeout.py");
            version_descendant_script(
                &script,
                &parent_pid_file,
                &child_pid_file,
                &app_marker,
                true,
            );
            let (def, _) = codex_def(&work, "codex-ver-timeout", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(clowder_daemon::targets::TargetProbeCoordinator::new(
                registry.instance_count(),
            ));
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            let audit_start = begin_process_signal_audit_for_test();
            let started = Instant::now();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_ver_timeout", "codex-ver-timeout", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let parent_pid = wait_file_text(&parent_pid_file, "timeout parent pid").await;
            let descendant_pid = wait_file_text(&child_pid_file, "timeout descendant pid").await;
            wait_reader_count(VERSION_READER, 1, "version stdout held open").await;
            let response = recv_target_response(
                &mut rx,
                "req_ver_timeout",
                "version output timeout after direct child reap",
                Duration::from_secs(7),
            )
            .await;
            assert!(!response.ok, "{response:?}");
            assert!(!app_marker.exists());
            assert!(
                started.elapsed() >= Duration::from_millis(4500),
                "version output timeout returned before its deadline: {:?}",
                started.elapsed()
            );
            join_tasks(&mut tasks).await;
            wait_reader_thread_gone(VERSION_READER, "timeout after version child reap").await;
            assert!(!process_alive(parent_pid));
            let audit = take_process_signal_audit_for_test(audit_start);
            assert_eq!(
                audit
                    .iter()
                    .filter(|signal| signal.target.abs() == parent_pid)
                    .map(|signal| (signal.target, signal.owned))
                    .collect::<Vec<_>>(),
                vec![(-parent_pid, true)],
                "expected only the owned pre-reap group sweep"
            );
            assert!(
                live_process(descendant_pid),
                "independent-session descendant must not be killed on version output timeout"
            );
            kill_descendant(descendant_pid).await;
            registry.shutdown_shared().await;
        }

        #[tokio::test]
        async fn managed_version_descendant_is_stopped_on_cancel() {
            managed_version_descendant(true).await;
        }
        #[tokio::test]
        async fn managed_version_descendant_is_stopped_on_timeout() {
            managed_version_descendant(false).await;
        }

        async fn managed_version_descendant(cancel: bool) {
            if ran_version_case_in_child() {
                return;
            }
            let work = TempDir::new().unwrap();
            let path = work.path();
            let script = path.join("managed.py");
            let app = path.join("app");
            let leader = path.join("leader");
            let child = path.join("child");
            version_descendant_script(&script, &leader, &child, &app, false);
            let (def, _) = codex_def(&work, "managed", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(TargetProbeCoordinator::new(1));
            let (tx, mut rx) = mpsc::channel(4);
            let (_conn, connection) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                registry.clone(),
                codex_request("managed", "managed", path.to_str().unwrap()),
                tx,
                connection,
                Instant::now() + Duration::from_secs(9),
                &mut tasks
            ));
            let pid = wait_file_text(&leader, "leader").await;
            let descendant = wait_file_text(&child, "child").await;
            wait_reader_count(VERSION_READER, 1, "version stdout held open").await;
            timeout(Duration::from_secs(2), async {
                while live_process(pid) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(live_process(descendant));
            if cancel {
                assert!(coordinator.cancel_request("managed"));
            } else {
                assert!(
                    !recv_target_response(
                        &mut rx,
                        "managed",
                        "managed timeout",
                        Duration::from_secs(6)
                    )
                    .await
                    .ok
                );
            }
            join_tasks(&mut tasks).await;
            if cancel {
                assert!(rx.try_recv().is_err());
            }
            wait_reader_thread_gone(VERSION_READER, "managed group").await;
            assert!(!process_alive(pid));
            let survived = timeout(Duration::from_secs(1), async {
                while live_process(descendant) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_err();
            if survived {
                kill_descendant(descendant).await;
            }
            assert!(!survived, "managed descendant survived cleanup");
            assert!(!app.exists());
        }

        struct WriteProbeControl {
            launch_calls: AtomicUsize,
            scripts: Vec<std::path::PathBuf>,
            clock: std::path::PathBuf,
            hang_first_probe: bool,
        }

        struct WriteProbeAdapter {
            process: Arc<BoundedStdioProcess>,
            clock: PathBuf,
            calls: AtomicUsize,
            hang_first_probe: bool,
        }

        impl AgentAdapter for WriteProbeAdapter {
            fn process_exited(&self) -> bool {
                self.process.has_exited()
            }

            fn probe_directory<'a>(
                &'a self,
                _directory: &'a Path,
            ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
                Box::pin(async move {
                    let call = self.calls.fetch_add(1, Ordering::SeqCst);
                    if self.hang_first_probe && call == 1 {
                        // This writer stays in front of A until the test
                        // releases the reader, so A cannot reach write(2).
                        let process = self.process.clone();
                        let mut writer = Box::pin(async move {
                            process
                                .write_async(vec![b'c'; 65536], StdioWritePolicy::Chat)
                                .await
                        });
                        std::future::poll_fn(|cx| {
                            assert!(writer.as_mut().poll(cx).is_pending());
                            std::task::Poll::Ready(())
                        })
                        .await;
                        tokio::spawn(writer);
                        std::fs::write(self.clock.join("queued"), "A").unwrap();
                    }
                    if self.hang_first_probe && call == 2 {
                        std::fs::write(self.clock.join("next"), "B").unwrap();
                    }
                    self.process
                        .write_async(vec![b'p'; 16384], StdioWritePolicy::Probe)
                        .await
                        .map_err(|_| AdapterError::Protocol("probe write failed".into()))?;
                    Ok(AdapterDirectoryProbe {
                        models: Vec::new(),
                        capabilities: Some(clowder_daemon::adapter::AdapterCapabilities {
                            supports_interrupt: false,
                            ..clowder_daemon::adapter::AdapterCapabilities::default()
                        }),
                    })
                })
            }

            fn create_session<'a>(
                &'a self,
                _request: SessionCreateRequest,
            ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn adopt_session<'a>(
                &'a self,
                _request: SessionAdoptRequest,
            ) -> AdapterFuture<
                'a,
                Result<Option<clowder_daemon::adapter::AdapterCapabilities>, AdapterError>,
            > {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn open_turn<'a>(
                &'a self,
                _native_session_id: &'a str,
                _request: TurnRequest,
            ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn interrupt<'a>(
                &'a self,
                _native_session_id: &'a str,
                _turn_handle: &'a clowder_daemon::adapter::NativeTurnHandle,
            ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn get_permission<'a>(
                &'a self,
                _native_session_id: &'a str,
                _request_id: &'a str,
            ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn reply_permission<'a>(
                &'a self,
                _native_session_id: &'a str,
                _request_id: &'a str,
                _decision: PermissionDecision,
                _message: Option<&'a str>,
            ) -> AdapterFuture<'a, Result<(), AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn get_form<'a>(
                &'a self,
                _native_session_id: &'a str,
                _form_id: &'a str,
            ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn reply_form<'a>(
                &'a self,
                _native_session_id: &'a str,
                _form_id: &'a str,
                _answer: serde_json::Map<String, serde_json::Value>,
            ) -> AdapterFuture<'a, Result<(), AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn cancel_form<'a>(
                &'a self,
                _native_session_id: &'a str,
                _form_id: &'a str,
                _message: Option<&'a str>,
            ) -> AdapterFuture<'a, Result<(), AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn recover_turn<'a>(
                &'a self,
                _native_session_id: &'a str,
                _turn_handle: &'a clowder_daemon::adapter::NativeTurnHandle,
            ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
                Box::pin(async { Err(AdapterError::Unsupported("unused".into())) })
            }

            fn shutdown(&self) -> AdapterFuture<'_, ()> {
                Box::pin(async move {
                    let _ = self.process.shutdown().await;
                })
            }
        }

        struct WriteProbeFactory {
            control: Arc<WriteProbeControl>,
        }

        impl AdapterFactory for WriteProbeFactory {
            fn tool_id(&self) -> &str {
                "opencode"
            }

            fn tool_label(&self) -> &str {
                "OpenCode"
            }

            fn process_policy(&self) -> ProcessLifecyclePolicy {
                ProcessLifecyclePolicy::LongLivedShared
            }

            fn is_available(&self, _def: &InstanceDef) -> bool {
                true
            }

            fn launch<'a>(
                &'a self,
                _request: AdapterLaunchRequest<'a>,
            ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
                let control = Arc::clone(&self.control);
                Box::pin(async move {
                    let call = control.launch_calls.fetch_add(1, Ordering::SeqCst);
                    let script = control
                        .scripts
                        .get(call)
                        .or_else(|| control.scripts.last())
                        .expect("probe scripts")
                        .clone();
                    let ready = control.clock.join(format!("probe-ready-{call}"));
                    let mut cmd = std::process::Command::new(&script);
                    cmd.arg(&ready);
                    let process = Arc::new(BoundedStdioProcess::spawn(
                        cmd,
                        StdioShutdownPolicy::default(),
                    )?);
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while !ready.exists() {
                        assert!(
                            Instant::now() < deadline,
                            "write-probe ready marker timeout"
                        );
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(Arc::new(WriteProbeAdapter {
                        process,
                        clock: control.clock.clone(),
                        calls: AtomicUsize::new(0),
                        hang_first_probe: control.hang_first_probe,
                    }) as Arc<dyn AgentAdapter>)
                })
            }
        }

        fn write_probe_script(path: &Path, pid_file: &Path, stopped: bool) {
            let body = if stopped {
                format!(
                    r#"#!/usr/bin/python3
import fcntl, os, sys, time
READY = sys.argv[1]
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write('ready')
time.sleep(120)
"#,
                    pid = pid_file.display().to_string()
                )
            } else {
                format!(
                    r#"#!/usr/bin/python3
import fcntl, os, sys, time
READY = sys.argv[1]
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open({pid:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write('ready')
if os.path.exists(os.path.join(os.path.dirname(READY),'block')):
    sys.stdin.buffer.read(16384)
    limit=time.monotonic()+5
    while not os.path.exists(os.path.join(os.path.dirname(READY),'release')) and time.monotonic()<limit:
        time.sleep(0.002)
while True:
    chunk = sys.stdin.buffer.read(4096)
    if not chunk:
        time.sleep(0.05)
"#,
                    pid = pid_file.display().to_string()
                )
            };
            write_script(path, &body);
        }

        fn write_probe_registry(
            work: &TempDir,
            stopped: bool,
        ) -> (
            Arc<TargetRegistry>,
            Arc<WriteProbeControl>,
            std::path::PathBuf,
        ) {
            let clock = work.path().join("probe-clock");
            std::fs::create_dir_all(&clock).unwrap();
            let pid_file = work.path().join("write-probe.pid");
            let stopped_script = work.path().join("write-probe-stopped.py");
            let healthy_script = work.path().join("write-probe-healthy.py");
            write_probe_script(&stopped_script, &pid_file, true);
            write_probe_script(&healthy_script, &pid_file, false);
            let scripts = if stopped {
                vec![stopped_script, healthy_script]
            } else {
                vec![healthy_script]
            };
            let control = Arc::new(WriteProbeControl {
                launch_calls: AtomicUsize::new(0),
                scripts,
                clock,
                hang_first_probe: !stopped,
            });
            let mut adapter_registry = AdapterRegistry::new();
            assert!(adapter_registry.register(Arc::new(WriteProbeFactory {
                control: Arc::clone(&control),
            })));
            let def = InstanceDef {
                id: "write-probe".into(),
                tool: "opencode".into(),
                binary: work.path().join("write-probe-binary"),
                args: Vec::new(),
                env_allowlist: Vec::new(),
                config_sources: Vec::new(),
                root: work.path().join("write-probe-root"),
                allowed_directories: vec![work.path().to_path_buf()],
                allowed_git_metadata_roots: Vec::new(),
                system_account: Some(effective_account()),
            };
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(adapter_registry)),
            );
            (registry, control, pid_file)
        }

        #[tokio::test]
        async fn coordinator_cancel_unattempted_probe_preserves_pid_and_capabilities() {
            let work = TempDir::new().unwrap();
            let (registry, control, pid_file) = write_probe_registry(&work, false);
            std::fs::write(control.clock.join("block"), "hold").unwrap();
            let coordinator = Arc::new(TargetProbeCoordinator::new(1));
            let (tx, mut rx) = mpsc::channel(8);
            let (_conn, connection) = watch::channel(false);
            let mut tasks = JoinSet::new();
            let dispatch = |id: &str, tasks: &mut JoinSet<()>| {
                assert!(coordinator.dispatch(
                    registry.clone(),
                    codex_request(id, "write-probe", work.path().to_str().unwrap()),
                    tx.clone(),
                    connection.clone(),
                    Instant::now() + Duration::from_secs(8),
                    tasks
                ))
            };
            dispatch("warm", &mut tasks);
            assert!(
                recv_target_response(&mut rx, "warm", "warm", Duration::from_secs(3))
                    .await
                    .ok
            );
            let pid = wait_file_text(&pid_file, "warm").await;
            let caps = registry
                .probed_capabilities("write-probe")
                .expect("warm capabilities");
            dispatch("queued", &mut tasks);
            wait_for_file(&control.clock.join("queued"), "queued A").await;
            assert!(coordinator.cancel_request("queued"));
            dispatch("next", &mut tasks);
            wait_for_file(&control.clock.join("next"), "B on same adapter").await;
            assert_eq!(registry.probed_capabilities("write-probe"), Some(caps));
            assert!(live_process(pid));
            std::fs::write(control.clock.join("release"), "go").unwrap();
            assert!(
                recv_target_response(&mut rx, "next", "B", Duration::from_secs(3))
                    .await
                    .ok
            );
            join_tasks(&mut tasks).await;
            assert_eq!(control.launch_calls.load(Ordering::SeqCst), 1);
            assert_eq!(wait_file_text(&pid_file, "B").await, pid);
            assert!(rx.try_recv().is_err());
            registry.shutdown_shared().await;
            wait_process_gone(pid, "write probe").await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn coordinator_cancel_contaminated_probe_evicts_and_next_probe_launches_fresh() {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let (registry, control, pid_file) = write_probe_registry(&work, true);
            let coordinator = Arc::new(clowder_daemon::targets::TargetProbeCoordinator::new(
                registry.instance_count(),
            ));
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_write_probe_a", "write-probe", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let old_pid = timeout(
                Duration::from_secs(3),
                wait_file_text(&pid_file, "write-probe pid"),
            )
            .await
            .expect("write-probe pid timeout");
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(coordinator.cancel_request("req_write_probe_a"));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_write_probe_b", "write-probe", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            let response = recv_target_response(
                &mut rx,
                "req_write_probe_b",
                "fresh probe after contaminated cancellation",
                Duration::from_secs(5),
            )
            .await;
            assert!(response.ok, "{response:?}");
            join_tasks(&mut tasks).await;
            assert_eq!(control.launch_calls.load(Ordering::SeqCst), 2);
            wait_process_gone(old_pid, "contaminated write-probe child").await;
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_write_probe_a");
            }
            registry.shutdown_shared().await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn coordinator_cancel_healthy_probe_immediately_reuses_adapter_for_next_probe() {
            let work = TempDir::new().unwrap();
            let directory = std::fs::canonicalize(work.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let launch_log = work.path().join("healthy-reuse-launch.log");
            let seen_file = work.path().join("healthy-reuse-model-list-seen");
            let release = work.path().join("healthy-reuse-release");
            let script = work.path().join("healthy-reuse.py");
            write_script(
                &script,
                &format!(
                    r#"#!/usr/bin/python3
import json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({launch:?}, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        with open({seen:?}, 'a', encoding='utf-8') as handle:
            handle.write('seen\n')
        while not os.path.exists({release:?}):
            time.sleep(0.01)
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'data': [{{'id': 'gpt-5', 'displayName': 'GPT-5', 'supportedReasoningEfforts': [{{'reasoningEffort': 'high'}}]}}]}}}})
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
"#,
                    launch = launch_log.display().to_string(),
                    seen = seen_file.display().to_string(),
                    release = release.display().to_string()
                ),
            );
            let (def, _) = codex_def(&work, "codex-healthy-reuse", &script);
            let registry = Arc::new(
                TargetRegistry::new("env_pair", effective_account(), vec![def])
                    .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
            );
            let coordinator = Arc::new(clowder_daemon::targets::TargetProbeCoordinator::new(
                registry.instance_count(),
            ));
            let (outbound, mut rx) = mpsc::channel(16);
            let (_conn_tx, conn_rx) = watch::channel(false);
            let mut tasks = JoinSet::new();
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_healthy_a", "codex-healthy-reuse", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            wait_for_file(&seen_file, "healthy model/list write complete").await;
            assert!(coordinator.cancel_request("req_healthy_a"));
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                codex_request("req_healthy_b", "codex-healthy-reuse", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(8),
                &mut tasks,
            ));
            std::fs::write(&release, "go").unwrap();
            let response = recv_target_response(
                &mut rx,
                "req_healthy_b",
                "immediate next probe on healthy adapter",
                Duration::from_secs(4),
            )
            .await;
            assert!(response.ok, "{response:?}");
            assert_eq!(response.models.len(), 1);
            let model = &response.models[0];
            assert_eq!(model.provider_id, "codex");
            assert_eq!(model.id, "gpt-5");
            assert_eq!(model.variants, ["high"]);
            join_tasks(&mut tasks).await;
            let capabilities = registry
                .probed_capabilities("codex-healthy-reuse")
                .expect("next probe should cache confirmed capabilities");
            assert!(capabilities.supports_delegation);
            let launches = std::fs::read_to_string(&launch_log)
                .unwrap()
                .lines()
                .count();
            assert_eq!(
                launches, 1,
                "healthy adapter was not reused after a completed-write cancel"
            );
            let responses = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            for message in responses {
                let response: TargetResponse = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                assert_ne!(response.request_id, "req_healthy_a");
            }
            registry.shutdown_shared().await;
        }
    }
}

mod hermes_probe_write_tests {
    use super::*;
    use clowder_daemon::acp::find_hermes_home_processes;
    use clowder_daemon::adapter::AdapterRegistry;
    use clowder_daemon::targets::{
        ConfigSource, ConfigSourceKind, InstanceDef, TargetProbeCoordinator, TargetRegistry,
    };
    use clowder_protocol::{
        TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
        TargetRequest, TargetResponse,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use tokio::sync::{mpsc, watch};
    use tokio::task::JoinSet;
    use tokio::time::{Duration, Instant, timeout};
    use tokio_tungstenite::tungstenite::Message;

    fn hermes_request(id: &str, instance: &str, directory: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(instance.into()),
            directory: Some(directory.into()),
            expected_system_account: Some(effective_account()),
        }
    }

    fn list_request(id: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(effective_account()),
        }
    }

    fn parse_message(message: Message) -> TargetResponse {
        match message {
            Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
            _ => panic!("expected text target response"),
        }
    }

    async fn wait_metrics(
        coordinator: &TargetProbeCoordinator,
        mut predicate: impl FnMut(clowder_daemon::targets::TargetProbeMetricsSnapshot) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = coordinator.metrics();
            if predicate(snapshot) {
                return;
            }
            assert!(Instant::now() < deadline, "metrics timeout: {snapshot:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn process_dead(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state == "Z" || state == "X"),
        }
    }

    #[tokio::test]
    async fn production_hermes_stopped_stdin_repeated_cancel_keeps_list_responsive_and_evicts_dead_adapter()
     {
        let work = TempDir::new().unwrap();
        let root = std::fs::canonicalize(work.path()).unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let config_dir = root.join("config-source");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_source = config_dir.join("config.yaml");
        std::fs::write(
            &config_source,
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
        )
        .unwrap();
        let config_source = std::fs::canonicalize(&config_source).unwrap();
        let installs_dir = root.join("installs-source");
        let installs_source = installs_dir.join("installs");
        std::fs::create_dir_all(&installs_source).unwrap();
        let installs_source = std::fs::canonicalize(&installs_source).unwrap();
        let instance_root = root.join("hermes-root");
        std::fs::create_dir_all(&instance_root).unwrap();
        let instance_root = std::fs::canonicalize(&instance_root).unwrap();
        let launch_log = root.join("hermes-app-server-launches.log");
        let ready_file = root.join("hermes-app-server-ready.pid");
        let script = root.join("fake-hermes-stop-reading.py");
        let body = r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
LAUNCH_LOG = __LAUNCH_LOG__
READY_FILE = __READY_FILE__
with open(LAUNCH_LOG, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(os.path.join(os.path.dirname(LAUNCH_LOG), 'pipe-size'), 'w', encoding='utf-8') as handle:
    handle.write(str(fcntl.fcntl(0, 1032)))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {
            'protocolVersion': 1,
            'agentInfo': {'name': 'fake-hermes', 'version': '1.0.0'},
            'agentCapabilities': {'loadSession': True},
            'authMethods': [],
        }})
    elif method == 'initialized':
        with open(READY_FILE, 'w', encoding='utf-8') as handle:
            handle.write(str(os.getpid()))
        break
    elif method == 'session/cancel':
        continue
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'unknown'}})
# Handshake complete: stop reading stdin so repeated cancelled session/new
# probe writes fill the bounded pipe.
time.sleep(120)
"#
        .replace(
            "__LAUNCH_LOG__",
            &format!("{:?}", launch_log.display().to_string()),
        )
        .replace(
            "__READY_FILE__",
            &format!("{:?}", ready_file.display().to_string()),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let def = InstanceDef {
            id: "hermes-stop".into(),
            tool: "hermes".into(),
            binary: std::fs::canonicalize(&script).unwrap(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: vec![
                ConfigSource {
                    kind: ConfigSourceKind::HermesConfigReadOnly,
                    path: Some(config_source.clone()),
                    endpoint: None,
                },
                ConfigSource {
                    kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                    path: Some(installs_source.clone()),
                    endpoint: None,
                },
                ConfigSource {
                    kind: ConfigSourceKind::CredentialBrokerLoopback,
                    path: None,
                    endpoint: Some("http://127.0.0.1:9".into()),
                },
            ],
            root: instance_root.clone(),
            allowed_directories: vec![project.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        };
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![def])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(64);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let directory = project.to_string_lossy().into_owned();

        let launch_count = || -> usize {
            std::fs::read_to_string(&launch_log)
                .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
                .unwrap_or(0)
        };
        let latest_launch = || -> Option<i32> {
            std::fs::read_to_string(&launch_log).ok().and_then(|text| {
                text.lines()
                    .last()
                    .and_then(|line| line.trim().parse().ok())
            })
        };
        let ready_pid = || -> Option<i32> {
            std::fs::read_to_string(&ready_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
        };
        let mut launches_seen = 0usize;
        let mut expect_new_launch = false;
        let mut evicted_pid: Option<i32> = None;
        for round in 0..200 {
            let request_id = format!("req_hermes_stop_{round}");
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                hermes_request(&request_id, "hermes-stop", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let launches = launch_count();
                let ready = ready_pid();
                let ready_for_latest = latest_launch().is_some() && ready == latest_launch();
                let advanced = !expect_new_launch || launches > launches_seen;
                if ready_for_latest && advanced {
                    launches_seen = launches;
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "hermes handshake timeout (launches={launches}, expected_new={expect_new_launch})"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let current_pid = latest_launch().unwrap();
            expect_new_launch = false;
            let pipe_size: usize = std::fs::read_to_string(root.join("pipe-size"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(pipe_size, 4096, "hermes test child pipe size not shrunk");
            tokio::time::sleep(Duration::from_millis(5)).await;
            let list_id = format!("req_hermes_stop_list_{round}");
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                list_request(&list_id),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let mut list_response = None;
            let list_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < list_deadline {
                match timeout(Duration::from_millis(250), rx.recv()).await {
                    Ok(Some(message)) => {
                        let response = parse_message(message);
                        if response.request_id == list_id {
                            list_response = Some(response);
                            break;
                        }
                        panic!("hermes probe response completed while cancelled: {response:?}");
                    }
                    Ok(None) => panic!("outbound channel closed"),
                    Err(_) => {}
                }
            }
            let list_response = list_response
                .expect("list_instances must stay responsive during blocked Hermes probe write");
            assert!(list_response.ok, "{list_response:?}");
            assert!(
                list_response
                    .instances
                    .iter()
                    .any(|item| item.id == "hermes-stop")
            );
            assert!(coordinator.cancel_request(&request_id));
            tokio::time::sleep(Duration::from_millis(30)).await;
            wait_metrics(&coordinator, |m| {
                m.active_requests == 0 && m.active_checks == 0 && m.running_checks == 0
            })
            .await;
            if process_dead(current_pid) {
                evicted_pid = Some(current_pid);
                expect_new_launch = true;
            }
            if let Some(pid) = evicted_pid
                && !expect_new_launch
                && current_pid != pid
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            evicted_pid.is_some(),
            "blocked Hermes stdin write never evicted the stopped-reading adapter"
        );
        assert!(
            launch_count() >= 2,
            "evicted Hermes adapter was not replaced by a fresh launch"
        );
        assert!(rx.try_recv().is_err());
        while !tasks.is_empty() {
            let _ = timeout(Duration::from_secs(3), tasks.join_next())
                .await
                .expect("hermes task join timeout");
        }
        registry.shutdown_shared().await;
        if let Ok(text) = std::fs::read_to_string(&launch_log) {
            for line in text.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while process_alive(pid) {
                        assert!(Instant::now() < deadline, "hermes pid {pid} survived");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
        }
        let sessions = instance_root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
        if let Ok(entries) = std::fs::read_dir(&sessions) {
            for entry in entries.flatten() {
                let home = entry.path().join("home").join(".hermes");
                assert!(
                    find_hermes_home_processes(&home).is_empty(),
                    "no residual Hermes process may remain for {home:?}"
                );
            }
        }
    }
}

mod stdio_write_boundary_tests {
    use super::*;
    use clowder_daemon::acp::AcpClient;
    use clowder_daemon::adapter::{
        AdapterRegistry, BoundedStdioProcess, StdioShutdownPolicy, StdioWritePolicy,
        begin_process_signal_audit_for_test, configure_stdin_nonblock_failure_for_test,
        take_process_signal_audit_for_test,
    };
    use clowder_daemon::codex::{
        ApprovalFailClosedPolicy, CodexClient, CodexTransport, StdioTransport,
    };
    use clowder_daemon::targets::{
        ConfigSource, ConfigSourceKind, InstanceDef, TargetProbeCoordinator, TargetRegistry,
    };
    use clowder_protocol::{
        TARGET_ACTION_CHECK_DIRECTORY, TARGET_REQUEST_TYPE, TargetRequest, TargetResponse,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{mpsc, watch};
    use tokio::task::JoinSet;
    use tokio::time::{Duration, Instant, sleep, timeout};

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn process_dead(pid: i32) -> bool {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state == "Z" || state == "X"),
        }
    }

    async fn wait_file(path: &Path, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if path.exists() {
                return;
            }
            assert!(Instant::now() < deadline, "timeout waiting for {what}");
            sleep(Duration::from_millis(5)).await;
        }
    }

    const REAP_BUDGET: Duration = Duration::from_secs(4);

    async fn wait_reaped(pid: i32, what: &str) {
        let deadline = Instant::now() + REAP_BUDGET;
        while !process_dead(pid) {
            assert!(Instant::now() < deadline, "{what}: pid {pid} not reaped");
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn blocking_ready_script(path: &Path, ready: &Path, body_after_ready: &str) {
        let body = format!(
            r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
READY = {ready:?}
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
{body_after_ready}
"#,
            ready = ready.display().to_string(),
            body_after_ready = body_after_ready
        );
        write_script(path, &body);
    }

    fn start_heartbeat() -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ticks);
        let handle = tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(10)).await;
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        (ticks, handle)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_thread_full_pipe_probe_notification_fails_closed_without_blocking_runtime() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("notify-ready.pid");
        let script = work.path().join("notify-stall.py");
        blocking_ready_script(&script, &ready, "time.sleep(120)\n");
        let mut transport =
            StdioTransport::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
        transport.set_probe_mode(true);
        let pid = transport.pid().unwrap() as i32;
        let client = Arc::new(CodexClient::new_with_probe_mode(
            Arc::new(transport),
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::MethodNotFound,
            true,
        ));
        wait_file(&ready, "notification fake ready").await;
        assert!(!process_dead(pid));

        let (ticks, heartbeat) = start_heartbeat();
        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(2),
            client.send_notification("delta", Some(json!({"blob": "x".repeat(8192)}))),
        )
        .await
        .expect("notification must not wedge the single-thread runtime");
        let elapsed = started.elapsed();
        heartbeat.abort();
        assert!(
            result.is_err(),
            "full-pipe probe notification must fail closed"
        );
        assert!(
            elapsed >= Duration::from_millis(180) && elapsed < Duration::from_millis(1500),
            "probe notification budget not honored: {elapsed:?}"
        );
        assert!(
            ticks.load(Ordering::SeqCst) >= 3,
            "single-thread runtime did not stay responsive during blocked notification"
        );
        // The OS can report death while the transport is still publishing the stop.
        // Require both observations within the original budget, before shutdown.
        let cleanup_started = Instant::now();
        wait_reaped(pid, "notification stalled child").await;
        loop {
            // A second read could see Stopping after the first already saw exit.
            let exited = client.process_exited();
            assert!(
                cleanup_started.elapsed() < REAP_BUDGET,
                "notification did not publish process exit within {REAP_BUDGET:?}"
            );
            if exited {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        assert!(
            timeout(Duration::from_secs(1), client.shutdown())
                .await
                .is_ok()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_thread_full_pipe_dispatcher_rejection_fails_closed_without_blocking_runtime() {
        dispatcher_rejection(true).await;
    }
    #[tokio::test]
    async fn chat_reader_rejection_bounds_synchronous_pipe_write() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("ready");
        let script = work.path().join("blocked.py");
        blocking_ready_script(&script, &ready, "time.sleep(8)");
        let transport =
            StdioTransport::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
        let pid = transport.pid().unwrap() as i32;
        wait_file(&ready, "reader rejection").await;
        let started = std::time::Instant::now();
        let result = tokio::task::spawn_blocking(move || {
            let result = transport.send_until(
                serde_json::json!({"id":"x".repeat(65536), "error":{"code":-32601}}),
                started + Duration::from_millis(400),
            );
            (transport, result)
        })
        .await
        .unwrap();
        assert!(result.1.is_err());
        assert!((Duration::from_millis(350)..Duration::from_secs(2)).contains(&started.elapsed()));
        wait_reaped(pid, "reader rejection").await;
    }

    #[tokio::test]
    async fn chat_dispatcher_rejection_obeys_request_deadline() {
        dispatcher_rejection(false).await;
    }
    async fn dispatcher_rejection(probe: bool) {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("reject-ready.pid");
        let script = work.path().join("reject-stall.py");
        blocking_ready_script(
            &script,
            &ready,
            r#"sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": "r" * 6000, "method": "item/tool/requestUserInput"}) + "\n")
sys.stdout.flush()
time.sleep(120)
"#,
        );
        let mut transport =
            StdioTransport::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
        transport.set_probe_mode(probe);
        let pid = transport.pid().unwrap() as i32;
        let client = Arc::new(CodexClient::new_with_probe_mode(
            Arc::new(transport),
            if probe {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(450)
            },
            ApprovalFailClosedPolicy::MethodNotFound,
            probe,
        ));
        wait_file(&ready, "reject fake ready").await;

        let (ticks, heartbeat) = start_heartbeat();
        let started = Instant::now();
        timeout(Duration::from_secs(3), async {
            while !process_dead(pid) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("dispatcher rejection write must fail closed");
        let elapsed = started.elapsed();
        heartbeat.abort();
        let budget = Duration::from_millis(1600);
        assert!(
            elapsed >= Duration::from_millis(180) && elapsed < budget,
            "dispatcher rejection budget not honored: {elapsed:?}"
        );
        assert!(
            ticks.load(Ordering::SeqCst) >= 3,
            "single-thread runtime did not stay responsive during blocked rejection response"
        );
        // The OS can report death before the transport publishes the completed reap.
        // Observe both within the same budget, before shutdown can drive cleanup.
        while started.elapsed() < budget && !client.process_exited() {
            sleep(Duration::from_millis(5)).await;
        }
        assert!(
            client.process_exited() && started.elapsed() < budget,
            "dispatcher did not publish process exit within {budget:?}"
        );
        assert!(
            timeout(Duration::from_secs(1), client.shutdown())
                .await
                .is_ok()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_thread_cancelled_blocked_probe_write_status_query_and_cleanup_do_not_stall() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("cancel-ready.pid");
        let script = work.path().join("cancel-stall.py");
        blocking_ready_script(&script, &ready, "time.sleep(120)\n");
        let mut transport =
            StdioTransport::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
        transport.set_probe_mode(true);
        let pid = transport.pid().unwrap() as i32;
        let client = Arc::new(CodexClient::new_with_probe_mode(
            Arc::new(transport),
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::MethodNotFound,
            true,
        ));
        wait_file(&ready, "cancel fake ready").await;
        let writing = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .request("probe/blob", Some(json!({"blob": "x".repeat(8192)})))
                    .await
            })
        };
        sleep(Duration::from_millis(60)).await;
        writing.abort();
        let _ = writing.await;
        assert_eq!(client.pending_len(), 0, "cancelled write leaked pending");

        let status_started = Instant::now();
        assert!(
            client.process_exited(),
            "cancelled probe write must not report reusable"
        );
        assert!(
            status_started.elapsed() < Duration::from_millis(80),
            "status query waited on the blocked write"
        );
        let cleanup = timeout(Duration::from_secs(2), client.shutdown()).await;
        assert!(cleanup.is_ok(), "cancelled probe write cleanup stalled");
        wait_reaped(pid, "cancelled probe write child").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_unwritten_probe_job_is_safe_and_never_kills_reused_process() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("unwritten-ready.pid");
        let release = work.path().join("unwritten-release");
        let script = work.path().join("unwritten.py");
        let body = format!(
            r#"#!/usr/bin/python3
import fcntl, os, sys, time
READY = {ready:?}
RELEASE = {release:?}
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
while not os.path.exists(RELEASE):
    time.sleep(0.01)
while True:
    chunk = sys.stdin.buffer.read(4096)
    if not chunk:
        time.sleep(0.1)
"#,
            ready = ready.display().to_string(),
            release = release.display().to_string()
        );
        write_script(&script, &body);
        let process = Arc::new(
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .unwrap(),
        );
        let pid = process.pid().unwrap() as i32;
        wait_file(&ready, "unwritten fake ready").await;
        // Chat write fills the pipe and holds the single writer boundary
        // without a probe deadline.
        let chat_process = Arc::clone(&process);
        let chat_write = tokio::spawn(async move {
            chat_process
                .write_async(vec![b'c'; 8192], StdioWritePolicy::Chat)
                .await
        });
        sleep(Duration::from_millis(60)).await;
        let probe_process = Arc::clone(&process);
        let probe_write = tokio::spawn(async move {
            probe_process
                .write_async(b"late-probe\n".to_vec(), StdioWritePolicy::Probe)
                .await
        });
        let probe_submitted = Instant::now();
        sleep(Duration::from_millis(40)).await;
        probe_write.abort();
        let _ = probe_write.await;
        assert!(
            !process.has_exited(),
            "queued cancellation must be immediately reusable"
        );
        // Keep the cancelled probe queued past its 250 ms probe deadline, then
        // let the actor dequeue it: cancellation before any write attempt must
        // win over the expired-deadline kill path and leave the process usable.
        let target_delay = Duration::from_millis(320);
        if let Some(remaining) = target_delay.checked_sub(probe_submitted.elapsed()) {
            sleep(remaining).await;
        }
        std::fs::write(&release, "go").unwrap();
        let chat_result = timeout(Duration::from_secs(2), chat_write)
            .await
            .expect("chat write timeout")
            .unwrap();
        assert!(chat_result.is_ok(), "{chat_result:?}");
        let deadline = Instant::now() + Duration::from_secs(1);
        while process.has_exited() && Instant::now() < deadline {
            sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !process.has_exited(),
            "cancelled unwritten probe job killed the reusable process"
        );
        assert!(!process_dead(pid));
        timeout(
            Duration::from_secs(1),
            process.write_async(b"next-probe\n".to_vec(), StdioWritePolicy::Probe),
        )
        .await
        .expect("next probe write timeout")
        .expect("reused process must accept the next probe frame");
        assert!(!process_dead(pid));
        process.terminate_now();
        wait_reaped(pid, "unwritten fake process").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_queue_wait_respects_absolute_deadline_for_sync_and_async() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("queue-full-ready.pid");
        let script = work.path().join("queue-full.py");
        blocking_ready_script(&script, &ready, "time.sleep(120)\n");
        let process = Arc::new(
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .unwrap(),
        );
        let pid = process.pid().unwrap() as i32;
        wait_file(&ready, "queue-full fake ready").await;
        // Occupy the writer actor with one Chat frame that partial-writes and
        // blocks on the stopped-reader pipe, then fill the bounded queue.
        let hold_process = Arc::clone(&process);
        let hold = tokio::spawn(async move {
            hold_process
                .write_async(vec![b'c'; 8192], StdioWritePolicy::Chat)
                .await
        });
        sleep(Duration::from_millis(80)).await;
        let mut queued = Vec::new();
        for _ in 0..32 {
            let queued_process = Arc::clone(&process);
            queued.push(tokio::spawn(async move {
                queued_process
                    .write_async(vec![b'q'; 64], StdioWritePolicy::Chat)
                    .await
            }));
        }
        sleep(Duration::from_millis(120)).await;
        assert!(!process.has_exited());
        let never = std::sync::atomic::AtomicBool::new(false);
        let sync_started = Instant::now();
        let sync_error =
            process.write_stdin_bounded(b"sync-probe\n", Duration::from_millis(250), &never);
        let sync_elapsed = sync_started.elapsed();
        assert!(sync_error.is_err());
        assert_eq!(sync_error.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            sync_elapsed >= Duration::from_millis(200) && sync_elapsed < Duration::from_millis(900),
            "sync probe queue wait did not honor absolute budget: {sync_elapsed:?}"
        );
        let async_started = Instant::now();
        let async_result = timeout(
            Duration::from_secs(1),
            process.write_async(b"async-probe\n".to_vec(), StdioWritePolicy::Probe),
        )
        .await
        .expect("async probe queue wait exceeded outer bound");
        let async_elapsed = async_started.elapsed();
        let async_error = async_result.expect_err("async probe queue wait must time out");
        assert_eq!(
            async_error.kind(),
            clowder_daemon::adapter::StdioWriteErrorKind::TimedOut
        );
        assert!(
            async_elapsed >= Duration::from_millis(200)
                && async_elapsed < Duration::from_millis(900),
            "async probe queue wait did not honor absolute budget: {async_elapsed:?}"
        );
        process.terminate_now();
        hold.abort();
        for task in queued {
            task.abort();
        }
        let _ = timeout(Duration::from_secs(2), process.shutdown()).await;
        wait_reaped(pid, "queue-full fake child").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reaped_child_with_stdin_holding_descendant_rejects_late_writes_without_signals() {
        let work = TempDir::new().unwrap();
        let parent_pid_file = work.path().join("late-parent.pid");
        let child_pid_file = work.path().join("late-child.pid");
        let script = work.path().join("late-descendant.py");
        let body = format!(
            r#"#!/usr/bin/python3
import os, subprocess, sys, time
with open({parent:?}, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
subprocess.Popen(
    [sys.executable, '-c', 'import os,sys,time\nopen(sys.argv[1], "w").write(str(os.getpid()))\ntime.sleep(120)\n', {child:?}],
    start_new_session=True,
)
deadline = time.time() + 5
while not os.path.exists({child:?}) and time.time() < deadline:
    time.sleep(0.01)
sys.exit(0)
"#,
            parent = parent_pid_file.display().to_string(),
            child = child_pid_file.display().to_string()
        );
        write_script(&script, &body);
        let audit_start = begin_process_signal_audit_for_test();
        let process = Arc::new(
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .unwrap(),
        );
        let pid = process.pid().unwrap() as i32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process.has_exited() {
            assert!(Instant::now() < deadline, "reaped child was not noticed");
            sleep(Duration::from_millis(5)).await;
        }
        let child_deadline = Instant::now() + Duration::from_secs(2);
        while !child_pid_file.exists() {
            assert!(
                Instant::now() < child_deadline,
                "late write descendant pid marker timeout"
            );
            sleep(Duration::from_millis(5)).await;
        }
        let descendant_pid: i32 = std::fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(process_dead(pid));
        let chat_error = process
            .write_async(b"late-chat\n".to_vec(), StdioWritePolicy::Chat)
            .await
            .expect_err("late Chat write after child reap must fail");
        assert_eq!(
            chat_error.kind(),
            clowder_daemon::adapter::StdioWriteErrorKind::Closed
        );
        let probe_error = process
            .write_async(b"late-probe\n".to_vec(), StdioWritePolicy::Probe)
            .await
            .expect_err("late Probe write after child reap must fail");
        assert_eq!(
            probe_error.kind(),
            clowder_daemon::adapter::StdioWriteErrorKind::Closed
        );
        let never = std::sync::atomic::AtomicBool::new(false);
        assert!(
            process
                .write_stdin_bounded(b"late-sync\n", Duration::from_millis(100), &never)
                .is_err()
        );
        assert!(process.write_stdin(b"late-sync\n").is_err());
        process.terminate_now();
        let _ = timeout(Duration::from_secs(1), process.shutdown()).await;
        drop(process);
        let audit = take_process_signal_audit_for_test(audit_start);
        assert_eq!(
            audit
                .iter()
                .filter(|signal| signal.target.abs() == pid)
                .map(|signal| (signal.target, signal.owned))
                .collect::<Vec<_>>(),
            vec![(-pid, true)],
            "expected only the owned pre-reap group sweep"
        );
        assert!(
            !process_dead(descendant_pid),
            "descendant holding stdin must still be alive after late writes"
        );
        unsafe {
            libc::kill(descendant_pid, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process_dead(descendant_pid) {
            assert!(
                Instant::now() < deadline,
                "late-write descendant {descendant_pid} did not exit"
            );
            sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partial_chat_write_cancel_fails_closed_and_reaps_connection() {
        let work = TempDir::new().unwrap();
        let ready = work.path().join("partial-chat-ready.pid");
        let script = work.path().join("partial-chat.py");
        blocking_ready_script(&script, &ready, "time.sleep(120)\n");
        let process = Arc::new(
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .unwrap(),
        );
        let pid = process.pid().unwrap() as i32;
        wait_file(&ready, "partial-chat fake ready").await;
        let writer_process = Arc::clone(&process);
        let writing = tokio::spawn(async move {
            writer_process
                .write_async(vec![b'p'; 16384], StdioWritePolicy::Chat)
                .await
        });
        sleep(Duration::from_millis(80)).await;
        assert!(!process.has_exited());
        writing.abort();
        let _ = writing.await;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process.has_exited() {
            assert!(
                Instant::now() < deadline,
                "partial Chat write cancel did not fail closed and stop connection"
            );
            sleep(Duration::from_millis(5)).await;
        }
        wait_reaped(pid, "partial-chat killed child").await;
        let _ = timeout(Duration::from_secs(1), process.shutdown()).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nonblocking_setup_failure_aborts_spawn_and_never_launches_adapter_without_budget() {
        let work = TempDir::new().unwrap();
        let started = work.path().join("nonblock-started.pid");
        let script = work.path().join("nonblock.py");
        let body = format!(
            "#!/usr/bin/python3\nimport os, time\nopen({:?}, 'w').write(str(os.getpid()))\ntime.sleep(120)\n",
            started.display().to_string()
        );
        write_script(&script, &body);
        struct FailureReset {
            script: std::path::PathBuf,
        }
        impl Drop for FailureReset {
            fn drop(&mut self) {
                configure_stdin_nonblock_failure_for_test(&self.script, false);
            }
        }
        configure_stdin_nonblock_failure_for_test(&script, true);
        let _reset = FailureReset {
            script: script.clone(),
        };
        let error =
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .expect_err("non-blocking setup failure must abort spawn");
        assert!(
            matches!(&error, clowder_daemon::opencode::AdapterError::StartFailed(detail) if detail.contains("non-blocking")),
            "unexpected error: {error:?}"
        );
        if let Ok(text) = std::fs::read_to_string(&started)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !process_dead(pid) {
                assert!(
                    Instant::now() < deadline,
                    "failed spawn child {pid} survived"
                );
                sleep(Duration::from_millis(5)).await;
            }
        }
        configure_stdin_nonblock_failure_for_test(&script, false);
        let process =
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .expect("spawn succeeds after failure injection is reset");
        let pid = process.pid().unwrap() as i32;
        wait_file(&started, "recovered spawn marker").await;
        process.terminate_now();
        wait_reaped(pid, "recovered spawn child").await;

        // Factory-level proof: a Codex probe whose app-server spawn fails the
        // non-blocking setup returns tool_unavailable without launching an
        // adapter, then succeeds once the failure is removed.
        let launch_log = work.path().join("factory-app-server.log");
        let factory_script = work.path().join("factory-codex.py");
        let factory_body = format!(
            r#"#!/usr/bin/python3
import json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
with open({log:?}, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'data': [{{'id': 'gpt-5', 'displayName': 'GPT-5', 'supportedReasoningEfforts': [{{'reasoningEffort': 'high'}}]}}]}}}})
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
"#,
            log = launch_log.display().to_string()
        );
        write_script(&factory_script, &factory_body);
        configure_stdin_nonblock_failure_for_test(&factory_script, true);
        struct FactoryFailureReset {
            script: std::path::PathBuf,
        }
        impl Drop for FactoryFailureReset {
            fn drop(&mut self) {
                configure_stdin_nonblock_failure_for_test(&self.script, false);
            }
        }
        let _factory_reset = FactoryFailureReset {
            script: factory_script.clone(),
        };
        let canonical_root = std::fs::canonicalize(work.path()).unwrap();
        let root = canonical_root.join("factory-codex-root");
        std::fs::create_dir_all(&root).unwrap();
        let auth_dir = canonical_root.join("factory-auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        let auth = auth_dir.join("auth.json");
        std::fs::write(&auth, "{\"token\":\"fixture\"}").unwrap();
        let def = InstanceDef {
            id: "codex-nonblock".into(),
            tool: "codex".into(),
            binary: std::fs::canonicalize(&factory_script).unwrap(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: vec![ConfigSource {
                kind: ConfigSourceKind::CodexAuthReadOnlyMount,
                path: Some(std::fs::canonicalize(&auth).unwrap()),
                endpoint: None,
            }],
            root: std::fs::canonicalize(&root).unwrap(),
            allowed_directories: vec![canonical_root.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        };
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![def])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(16);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let directory = canonical_root.to_string_lossy().into_owned();
        let request = |id: &str| TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-nonblock".into()),
            directory: Some(directory.clone()),
            expected_system_account: Some(effective_account()),
        };
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            request("req_nonblock_fail"),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let response = timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await.unwrap() {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let response: TargetResponse = serde_json::from_str(text.as_str()).unwrap();
                        if response.request_id == "req_nonblock_fail" {
                            break response;
                        }
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
        })
        .await
        .expect("nonblock failure response timeout");
        assert!(!response.ok, "{response:?}");
        assert_eq!(response.error.as_deref(), Some("tool_unavailable"));
        assert!(
            !launch_log.exists(),
            "adapter without a budgeted writer must not launch"
        );
        while !tasks.is_empty() {
            tasks.join_next().await.unwrap().unwrap();
        }
        configure_stdin_nonblock_failure_for_test(&factory_script, false);
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            request("req_nonblock_ok"),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let response = timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let response: TargetResponse = serde_json::from_str(text.as_str()).unwrap();
                        if response.request_id == "req_nonblock_ok" {
                            break response;
                        }
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
        })
        .await
        .expect("recovered probe response timeout");
        assert!(response.ok, "{response:?}");
        assert!(
            launch_log.exists(),
            "recovered probe did not launch app-server"
        );
        while !tasks.is_empty() {
            tasks.join_next().await.unwrap().unwrap();
        }
        registry.shutdown_shared().await;
        if let Ok(text) = std::fs::read_to_string(&launch_log) {
            for line in text.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    wait_reaped(pid, "factory app-server child").await;
                }
            }
        }
    }

    #[tokio::test]
    async fn graceful_eof_sweeps_managed_descendant_before_reaping_leader() {
        let work = TempDir::new().unwrap();
        let script = work.path().join("eof.py");
        let marker = work.path().join("ready");
        write_script(
            &script,
            &format!(
                r#"#!/usr/bin/python3
import subprocess,sys
p=subprocess.Popen(['sleep','10'],stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
with open({marker:?}+'.tmp','w') as f:
    f.write(str(p.pid))
import os
os.rename({marker:?}+'.tmp',{marker:?})
sys.stdin.read()
"#
            ),
        );
        let process =
            BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default())
                .unwrap();
        wait_file(&marker, "child of graceful parent").await;
        let pid = std::fs::read_to_string(&marker).unwrap().parse().unwrap();
        assert!(!process_dead(pid));
        timeout(Duration::from_secs(3), process.shutdown())
            .await
            .unwrap();
        wait_reaped(pid, "managed child after graceful shutdown").await;
    }

    #[tokio::test]
    async fn reaped_child_never_receives_late_write_failure_or_stop_signals() {
        let work = TempDir::new().unwrap();
        let audit_start = begin_process_signal_audit_for_test();
        let exit_script = work.path().join("exit-now.sh");
        write_script(&exit_script, "#!/bin/sh\nexit 0\n");
        let process =
            BoundedStdioProcess::spawn(Command::new(&exit_script), StdioShutdownPolicy::default())
                .unwrap();
        let pid = process.pid().unwrap() as i32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process.has_exited() {
            assert!(Instant::now() < deadline, "exit child was not reaped");
            sleep(Duration::from_millis(5)).await;
        }
        // Late write failure and terminate/stop paths must not signal the
        // already-reaped numeric PID or process group.
        let never = std::sync::atomic::AtomicBool::new(false);
        let _ = process.write_stdin_bounded(
            b"late-frame\n",
            std::time::Duration::from_millis(50),
            &never,
        );
        let _ = process.write_stdin(b"late-frame\n");
        process.terminate_now();
        let _ = timeout(Duration::from_secs(1), process.shutdown()).await;
        let audit_after_process = take_process_signal_audit_for_test(audit_start);
        assert_eq!(
            audit_after_process
                .iter()
                .filter(|signal| signal.target.abs() == pid)
                .map(|signal| (signal.target, signal.owned))
                .collect::<Vec<_>>(),
            vec![(-pid, true)],
            "expected only the owned pre-reap group sweep"
        );

        // Same via StdioTransport.stop_blocking after the child already exited
        // and was reaped.
        let transport_audit_start = begin_process_signal_audit_for_test();
        let transport =
            StdioTransport::spawn(Command::new(&exit_script), StdioShutdownPolicy::default())
                .unwrap();
        let transport_pid = transport.pid().unwrap() as i32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !transport.is_exited() {
            assert!(Instant::now() < deadline, "transport child was not reaped");
            sleep(Duration::from_millis(5)).await;
        }
        transport.stop_blocking();
        let audit_after_transport = take_process_signal_audit_for_test(transport_audit_start);
        assert_eq!(
            audit_after_transport
                .iter()
                .filter(|signal| signal.target.abs() == transport_pid)
                .map(|signal| (signal.target, signal.owned))
                .collect::<Vec<_>>(),
            vec![(-transport_pid, true)],
            "expected only the owned pre-reap group sweep"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn chat_slow_reader_beyond_probe_budget_completes_without_killing_codex_or_acp() {
        // Codex Chat transport: the reader pauses >250ms with a full pipe,
        // then resumes and reads the legitimate request; the probe kill budget
        // must not apply to normal execution.
        let work = TempDir::new().unwrap();
        let ready = work.path().join("chat-codex-ready.pid");
        let pause = work.path().join("chat-codex-pause");
        let script = work.path().join("chat-codex.py");
        let body = format!(
            r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
READY = {ready:?}
PAUSE = {pause:?}
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
while not os.path.exists(PAUSE):
    time.sleep(0.01)
time.sleep(0.6)
line = sys.stdin.readline()
message = json.loads(line)
sys.stdout.write(json.dumps({{'jsonrpc': '2.0', 'id': message.get('id'), 'result': {{}}}}) + "\n")
sys.stdout.flush()
time.sleep(120)
"#,
            ready = ready.display().to_string(),
            pause = pause.display().to_string()
        );
        write_script(&script, &body);
        let transport =
            StdioTransport::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
        let codex_pid = transport.pid().unwrap() as i32;
        let client = Arc::new(CodexClient::new(
            Arc::new(transport),
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::MethodNotFound,
        ));
        wait_file(&ready, "codex chat fake ready").await;
        std::fs::write(&pause, "go").unwrap();
        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(4),
            client.request("probe/large", Some(json!({"blob": "x".repeat(8192)}))),
        )
        .await
        .expect("codex chat slow reader request timeout")
        .expect("codex chat slow reader must not be killed by probe policy");
        assert!(result.get("result").is_some(), "{result:?}");
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "test did not exercise a >250ms slow reader"
        );
        assert!(!client.process_exited(), "codex chat process was killed");
        assert!(!process_dead(codex_pid));
        let _ = timeout(Duration::from_secs(2), client.shutdown()).await;
        wait_reaped(codex_pid, "codex chat fake").await;

        // ACP/Hermes Chat transport: same slow-reader contract after a normal
        // initialize handshake.
        let acp_ready = work.path().join("chat-acp-ready.pid");
        let acp_script = work.path().join("chat-acp.py");
        let acp_body = r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
READY = __READY__
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
with open(READY, 'w', encoding='utf-8') as handle:
    handle.write(str(os.getpid()))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + "\n")
    sys.stdout.flush()
first = json.loads(sys.stdin.readline())
if first.get('method') == 'initialize':
    send({'jsonrpc': '2.0', 'id': first.get('id'), 'result': {
        'protocolVersion': 1,
        'agentInfo': {'name': 'fake-hermes', 'version': '1.0.0'},
        'agentCapabilities': {'loadSession': True},
        'authMethods': [],
    }})
time.sleep(0.6)
while True:
    second = json.loads(sys.stdin.readline())
    if second.get('method') == 'session/prompt':
        send({'jsonrpc': '2.0', 'id': second.get('id'), 'result': {}})
        break
time.sleep(120)
"#
        .replace(
            "__READY__",
            &format!("{:?}", acp_ready.display().to_string()),
        );
        write_script(&acp_script, &acp_body);
        let process =
            BoundedStdioProcess::spawn(Command::new(&acp_script), StdioShutdownPolicy::default())
                .unwrap();
        let acp_pid = process.pid().unwrap() as i32;
        let stdout = process.take_stdout().unwrap();
        let acp = AcpClient::with_probe_mode(process, stdout, false);
        wait_file(&acp_ready, "acp chat fake ready").await;
        let initialize = timeout(Duration::from_secs(3), acp.initialize())
            .await
            .expect("acp initialize timeout")
            .expect("acp initialize");
        assert_eq!(initialize.protocol_version, 1);
        let started = Instant::now();
        let reply = timeout(
            Duration::from_secs(4),
            acp.request(
                "session/prompt",
                json!({"blob": "x".repeat(8192)}),
                Duration::from_secs(3),
            ),
        )
        .await
        .expect("acp chat slow reader request timeout")
        .expect("acp chat slow reader must not be killed by probe policy");
        assert_eq!(reply.result, json!({}));
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "test did not exercise a >250ms ACP slow reader"
        );
        assert!(!acp.process_exited(), "acp chat process was killed");
        assert!(!process_dead(acp_pid));
        let _ = timeout(Duration::from_secs(2), acp.shutdown()).await;
        wait_reaped(acp_pid, "acp chat fake").await;
    }
}

mod hermes_cleanup_ownership_tests {
    use super::*;
    use clowder_daemon::acp::{
        HermesLaunchOptions, active_hermes_cleanup_records_for_home, launch_hermes_with,
    };
    use clowder_daemon::adapter::{
        AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose, AdapterRegistry,
        configure_stdin_nonblock_failure_for_test,
    };
    use clowder_daemon::targets::{
        ConfigSource, ConfigSourceKind, InstanceDef, TargetProbeCoordinator, TargetRegistry,
    };
    use clowder_protocol::{
        TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
        TargetRequest, TargetResponse,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;
    use tokio::sync::{mpsc, watch};
    use tokio::task::JoinSet;
    use tokio::time::{Duration, Instant, sleep, timeout};

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn process_running(pid: i32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        match stat {
            Err(_) => false,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state != "Z" && state != "X"),
        }
    }

    async fn wait_until<F: FnMut() -> bool>(what: &str, mut predicate: F, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            if predicate() {
                return;
            }
            assert!(Instant::now() < deadline, "timeout waiting for {what}");
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn hermes_sources(work: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        let config_dir = work.path().join("cleanup-config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_source = config_dir.join("config.yaml");
        std::fs::write(
            &config_source,
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
        )
        .unwrap();
        let installs_dir = work.path().join("cleanup-installs");
        let installs_source = installs_dir.join("installs");
        std::fs::create_dir_all(&installs_source).unwrap();
        (
            std::fs::canonicalize(&config_source).unwrap(),
            std::fs::canonicalize(&installs_source).unwrap(),
        )
    }

    fn hermes_def(
        work: &TempDir,
        id: &str,
        script: &Path,
        config_source: &Path,
        installs_source: &Path,
    ) -> (InstanceDef, std::path::PathBuf) {
        let root = work.path().join(format!("root-{id}"));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let project = work.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        (
            InstanceDef {
                id: id.into(),
                tool: "hermes".into(),
                binary: std::fs::canonicalize(script).unwrap(),
                args: Vec::new(),
                env_allowlist: Vec::new(),
                config_sources: vec![
                    ConfigSource {
                        kind: ConfigSourceKind::HermesConfigReadOnly,
                        path: Some(config_source.to_path_buf()),
                        endpoint: None,
                    },
                    ConfigSource {
                        kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                        path: Some(installs_source.to_path_buf()),
                        endpoint: None,
                    },
                    ConfigSource {
                        kind: ConfigSourceKind::CredentialBrokerLoopback,
                        path: None,
                        endpoint: Some("http://127.0.0.1:9".into()),
                    },
                ],
                root: root.clone(),
                allowed_directories: vec![project],
                allowed_git_metadata_roots: Vec::new(),
                system_account: Some(effective_account()),
            },
            root,
        )
    }

    fn check_request(id: &str, instance: &str, directory: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(instance.into()),
            directory: Some(directory.into()),
            expected_system_account: Some(effective_account()),
        }
    }

    fn list_request(id: &str) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(effective_account()),
        }
    }

    fn parse_response(message: tokio_tungstenite::tungstenite::Message) -> TargetResponse {
        match message {
            tokio_tungstenite::tungstenite::Message::Text(text) => {
                serde_json::from_str(text.as_str()).unwrap()
            }
            other => panic!("expected text response, got {other:?}"),
        }
    }

    fn assert_no_cleanup_records(root: &Path) {
        let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
        let mut homes = 0;
        for session in std::fs::read_dir(sessions).unwrap() {
            let home = session.unwrap().path().join("home/.hermes");
            assert!(home.is_dir());
            assert_eq!(active_hermes_cleanup_records_for_home(&home), 0);
            homes += 1;
        }
        assert_eq!(homes, 1);
    }
    #[tokio::test]
    async fn hermes_cancel_retains_only_permit_until_agent_and_gateway_exit() {
        let work = TempDir::new().unwrap();
        let (config, installs) = hermes_sources(&work);
        let a = work.path().join("a.py");
        let b = work.path().join("b.py");
        let pids = work.path().join("pids");
        let eof = work.path().join("eof");
        let launched = work.path().join("second");
        write_script(
            &a,
            &format!(
                r#"#!/usr/bin/python3
import os,json,signal,subprocess,sys,time
signal.signal(signal.SIGTERM,signal.SIG_IGN)
child=subprocess.Popen(['sleep','12'],start_new_session=True,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
open({pids:?},'w').write(str(os.getpid())+' '+str(child.pid))
for line in sys.stdin:
    msg=json.loads(line)
    if msg.get('method')=='initialize':
        print(json.dumps({{'jsonrpc':'2.0','id':msg['id'],'result':{{'protocolVersion':1}}}}),flush=True)
    if msg.get('method')=='session/new':
        print(json.dumps({{'jsonrpc':'2.0','id':msg['id'],'error':{{'code':-32601,'message':'blocked'}}}}),flush=True)
open({eof:?},'w').close()
time.sleep(12)
"#
            ),
        );
        write_script(
            &b,
            &format!(
                r#"#!/usr/bin/python3
from pathlib import Path
def running(pid):
    try:
        return Path('/proc/'+pid+'/stat').read_text().rsplit(')',1)[1].split()[0] not in ('Z','X')
    except FileNotFoundError:
        return False
live=[pid for pid in Path({pids:?}).read_text().split() if running(pid)]
Path({launched:?}).write_text(' '.join(live))
raise SystemExit(1)
"#
            ),
        );
        let (first, root) = hermes_def(&work, "first", &a, &config, &installs);
        let (second, _) = hermes_def(&work, "second", &b, &config, &installs);
        let directory = first.allowed_directories[0].to_str().unwrap().to_owned();
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![first, second])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            2,
            clowder_daemon::targets::TargetProbeLimits {
                max_concurrent_checks: 1,
                max_queued_checks: 2,
                max_in_flight_per_instance: 4,
                max_in_flight_list_instances: 4,
            },
        ));
        let (tx, mut rx) = mpsc::channel(8);
        let (_conn, connection) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let deadline = Instant::now() + Duration::from_secs(12);
        assert!(coordinator.dispatch(
            registry.clone(),
            check_request("a", "first", &directory),
            tx.clone(),
            connection.clone(),
            deadline,
            &mut tasks
        ));
        wait_until("shutdown EOF", || eof.exists(), Duration::from_secs(3)).await;
        let ids: Vec<i32> = std::fs::read_to_string(pids)
            .unwrap()
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|pid| process_running(*pid)));
        assert!(coordinator.cancel_request("a"));
        assert!(coordinator.dispatch(
            registry.clone(),
            check_request("b", "second", &directory),
            tx,
            connection,
            deadline,
            &mut tasks
        ));
        sleep(Duration::from_millis(150)).await;
        assert!(process_running(ids[0]));
        assert_eq!(coordinator.available_permits().check_exec_available, 0);
        assert!(
            !launched.exists(),
            "independent instance B bypassed cleanup"
        );
        loop {
            let permits = coordinator.available_permits().check_exec_available;
            let started = launched.exists();
            if !ids.iter().any(|pid| process_running(*pid)) {
                break;
            }
            assert!(Instant::now() < deadline);
            assert_eq!(permits, 0);
            assert!(!started);
            sleep(Duration::from_millis(10)).await;
        }
        timeout(Duration::from_secs(3), async {
            while let Some(task) = tasks.join_next().await {
                task.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(launched).unwrap(),
            "",
            "B observed a live agent or gateway"
        );
        assert_eq!(parse_response(rx.recv().await.unwrap()).request_id, "b");
        assert!(rx.try_recv().is_err());
        assert_eq!(coordinator.available_permits().check_exec_available, 1);
        assert_no_cleanup_records(&root);
        registry.shutdown_shared().await;
    }

    #[tokio::test]
    async fn hermes_repeated_normal_protocol_error_cleanups_keep_records_bounded_without_global_flush()
     {
        let work = TempDir::new().unwrap();
        let (config_source, installs_source) = hermes_sources(&work);
        let script = work.path().join("hermes-normal-error.py");
        let body = r#"#!/usr/bin/python3
import json, sys, time
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {
            'protocolVersion': 1,
            'agentInfo': {'name': 'fake-hermes', 'version': '1.0.0'},
            'agentCapabilities': {'loadSession': True},
            'authMethods': [],
        }})
    elif method == 'initialized':
        continue
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'blocked'}})
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'unknown'}})
"#;
        write_script(&script, body);
        let (def, root) = hermes_def(
            &work,
            "hermes-normal-error",
            &script,
            &config_source,
            &installs_source,
        );
        let directory = def.allowed_directories[0].to_string_lossy().into_owned();
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![def])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let mut max_observed = 0usize;
        for round in 0..20 {
            let request_id = format!("req_normal_error_{round}");
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                check_request(&request_id, "hermes-normal-error", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let response = timeout(Duration::from_secs(3), async {
                loop {
                    let message = rx.recv().await.unwrap();
                    let response = parse_response(message);
                    if response.request_id == request_id {
                        break response;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: normal error response timeout"));
            assert!(!response.ok, "{response:?}");
            assert_no_cleanup_records(&root);
            let observed = registry.cleanup_scope().record_count();
            max_observed = max_observed.max(observed);
            assert!(
                observed <= 2,
                "round {round}: owner-scoped cleanup records accumulated: observed={observed}"
            );
        }
        while !tasks.is_empty() {
            let _ = timeout(Duration::from_secs(3), tasks.join_next())
                .await
                .expect("task join timeout");
        }
        assert!(
            max_observed <= 2,
            "cleanup records grew unbounded: max={max_observed}"
        );
        registry.shutdown_shared().await;
        let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
        if let Ok(entries) = std::fs::read_dir(&sessions) {
            for entry in entries.flatten() {
                let home = entry.path().join("home").join(".hermes");
                assert!(
                    clowder_daemon::acp::find_hermes_home_processes(&home).is_empty(),
                    "no residual Hermes process may remain for {home:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hermes_launch_early_exit_cleanup_is_owner_awaited_bounded_and_releases_permits() {
        let work = TempDir::new().unwrap();
        let (config_source, installs_source) = hermes_sources(&work);
        let script = work.path().join("hermes-early-exit.py");
        write_script(
            &script,
            r#"#!/usr/bin/python3
import json, sys, time
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {
            'protocolVersion': 1,
            'agentInfo': {'name': 'fake-hermes', 'version': '1.0.0'},
            'agentCapabilities': {'loadSession': True},
            'authMethods': [],
        }})
    elif method == 'initialized':
        continue
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'blocked'}})
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'unknown'}})
"#,
        );
        struct FailureReset {
            script: std::path::PathBuf,
        }
        impl Drop for FailureReset {
            fn drop(&mut self) {
                configure_stdin_nonblock_failure_for_test(&self.script, false);
            }
        }
        configure_stdin_nonblock_failure_for_test(&script, true);
        let _reset = FailureReset {
            script: script.clone(),
        };
        let (def, root) = hermes_def(
            &work,
            "hermes-early-exit",
            &script,
            &config_source,
            &installs_source,
        );
        let directory = def.allowed_directories[0].to_string_lossy().into_owned();
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![def])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let coordinator = Arc::new(TargetProbeCoordinator::new(registry.instance_count()));
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        for round in 0..12 {
            let request_id = format!("req_early_exit_{round}");
            assert!(coordinator.dispatch(
                Arc::clone(&registry),
                check_request(&request_id, "hermes-early-exit", &directory),
                outbound.clone(),
                conn_rx.clone(),
                Instant::now() + Duration::from_secs(5),
                &mut tasks,
            ));
            let response = timeout(Duration::from_secs(3), async {
                loop {
                    let message = rx.recv().await.unwrap();
                    let response = parse_response(message);
                    if response.request_id == request_id {
                        break response;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("early exit round {round}: response timeout"));
            assert!(!response.ok, "{response:?}");
            assert!(
                registry.cleanup_scope().record_count() <= 2,
                "early exit round {round}: connection cleanup records accumulated: {}",
                registry.cleanup_scope().record_count()
            );
            assert_no_cleanup_records(&root);
            let permits = coordinator.available_permits();
            assert_eq!(permits.check_exec_available, 4, "{permits:?}");
        }
        while !tasks.is_empty() {
            let _ = timeout(Duration::from_secs(3), tasks.join_next())
                .await
                .expect("early exit task join timeout");
        }
        assert_no_cleanup_records(&root);
        assert!(registry.cleanup_scope().record_count() <= 2);

        configure_stdin_nonblock_failure_for_test(&_reset.script, false);
        let request_id = "req_early_exit_recovered";
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request(request_id, "hermes-early-exit", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        let response = timeout(Duration::from_secs(3), async {
            loop {
                let message = rx.recv().await.unwrap();
                let response = parse_response(message);
                if response.request_id == request_id {
                    break response;
                }
            }
        })
        .await
        .expect("recovered response timeout");
        assert!(!response.ok, "{response:?}");
        while !tasks.is_empty() {
            let _ = timeout(Duration::from_secs(3), tasks.join_next())
                .await
                .expect("recovered task join timeout");
        }
        assert_no_cleanup_records(&root);
        assert!(registry.cleanup_scope().record_count() <= 2);
        let permits = coordinator.available_permits();
        assert_eq!(permits.check_exec_available, 4, "{permits:?}");
        registry.shutdown_shared().await;
    }

    #[tokio::test]
    async fn hermes_unrelated_chat_cleanup_does_not_hold_probe_permits_or_connection_drain() {
        let work = TempDir::new().unwrap();
        let (config_source, installs_source) = hermes_sources(&work);

        // Unrelated Chat-owned Hermes adapter with a stubborn gateway child:
        // dropping the adapter starts a real background teardown whose SIGTERM
        // grace remains unfinished for seconds.
        let stubborn_pid_file = work.path().join("chat-stubborn.pid");
        let marker = work.path().join("chat-sigterm.marker");
        let chat_script = work.path().join("hermes-chat-cleanup.py");
        let chat_body = r#"#!/usr/bin/python3
import json, os, subprocess, sys, time
PIDS = __PIDS__
MARKER = __MARKER__
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        stubborn = subprocess.Popen(
            [sys.executable, '-c',
             "import signal,sys,time\nmarker=sys.argv[1]\n"
             "def handler(*args):\n    open(marker,'w').write('sigterm')\n    time.sleep(120)\n"
             "signal.signal(signal.SIGTERM, handler)\n"
             "while True: time.sleep(1)\n", MARKER],
            env=os.environ.copy(), start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        with open(PIDS, 'w', encoding='utf-8') as handle:
            handle.write(str(stubborn.pid))
        send({'jsonrpc': '2.0', 'id': mid, 'result': {
            'protocolVersion': 1,
            'agentInfo': {'name': 'fake-hermes', 'version': '1.0.0'},
            'agentCapabilities': {'loadSession': True},
            'authMethods': [],
        }})
    elif method == 'initialized':
        continue
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'error': {'code': -32601, 'message': 'unknown'}})
"#
        .replace(
            "__PIDS__",
            &format!("{:?}", stubborn_pid_file.display().to_string()),
        )
        .replace("__MARKER__", &format!("{:?}", marker.display().to_string()));
        write_script(&chat_script, &chat_body);
        let (def_chat, chat_root) = hermes_def(
            &work,
            "hermes-chat-cleanup",
            &chat_script,
            &config_source,
            &installs_source,
        );
        let launch_options = AdapterLaunchOptions::default();
        let chat_adapter = launch_hermes_with(
            AdapterLaunchRequest {
                def: &def_chat,
                purpose: AdapterPurpose::Chat,
                model: None,
                session_id: Some("clw_cleanup_ownership_chat"),
                launch_options: &launch_options,
            },
            HermesLaunchOptions::from_env(),
        )
        .await
        .expect("chat Hermes adapter launch");
        wait_until(
            "chat stubborn gateway pid",
            || stubborn_pid_file.exists(),
            Duration::from_secs(5),
        )
        .await;
        let stubborn_pid: i32 = std::fs::read_to_string(&stubborn_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(process_running(stubborn_pid));
        drop(chat_adapter);
        wait_until(
            "unrelated chat cleanup SIGTERM marker",
            || marker.exists(),
            Duration::from_secs(5),
        )
        .await;
        assert!(
            process_running(stubborn_pid),
            "unrelated chat cleanup should still be in its grace window"
        );
        let chat_home = {
            let sessions = chat_root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
            let entries: Vec<_> = std::fs::read_dir(&sessions)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .collect();
            assert_eq!(entries.len(), 1, "expected one isolated chat session");
            entries[0].path().join("home").join(".hermes")
        };
        assert!(
            active_hermes_cleanup_records_for_home(&chat_home) >= 1,
            "chat teardown cleanup was not tracked while active for its own home"
        );

        // A probe on another Hermes instance whose launch is cancelled
        // completes its own local cleanup fast, returns its permits, and is
        // not extended by the unfinished unrelated chat cleanup.
        let probe_pid_file = work.path().join("probe-agent.pid");
        let probe_script = work.path().join("hermes-probe-blocked.py");
        let probe_body = format!(
            "#!/usr/bin/python3\nimport json,os,sys,time\nopen({:?},'w').write(str(os.getpid()))\nfor line in sys.stdin:\n    time.sleep(120)\n",
            probe_pid_file.display().to_string()
        );
        write_script(&probe_script, &probe_body);
        let (def_probe, _probe_root) = hermes_def(
            &work,
            "hermes-probe-owned",
            &probe_script,
            &config_source,
            &installs_source,
        );
        let directory = def_probe.allowed_directories[0]
            .to_string_lossy()
            .into_owned();
        let registry = Arc::new(
            TargetRegistry::new("env_pair", effective_account(), vec![def_probe])
                .with_adapter_registry(Arc::new(AdapterRegistry::with_builtin_tools())),
        );
        let limits = clowder_daemon::targets::TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 1,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(
            clowder_daemon::targets::TargetProbeCoordinator::with_limits(
                registry.instance_count(),
                limits,
            ),
        );
        let (outbound, mut rx) = mpsc::channel(32);
        let (_conn_tx, conn_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_owned_probe", "hermes-probe-owned", &directory),
            outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(5),
            &mut tasks,
        ));
        wait_until(
            "probe launched before cancel",
            || probe_pid_file.exists(),
            Duration::from_secs(5),
        )
        .await;
        let cancel_started = Instant::now();
        assert!(coordinator.cancel_request("req_owned_probe"));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = coordinator.metrics();
            if snapshot.active_requests == 0
                && snapshot.active_checks == 0
                && snapshot.running_checks == 0
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cancelled probe held permits on unrelated chat cleanup: {snapshot:?}"
            );
            sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cancel_started.elapsed() < Duration::from_millis(1200),
            "local cleanup waited for unrelated chat cleanup: {:?}",
            cancel_started.elapsed()
        );
        assert_eq!(coordinator.available_permits().check_exec_available, 1);
        assert!(
            process_running(stubborn_pid),
            "unrelated chat cleanup must still be unfinished when probe permits return"
        );
        assert!(rx.try_recv().is_err());
        while !tasks.is_empty() {
            let _ = timeout(Duration::from_secs(3), tasks.join_next())
                .await
                .expect("probe task join timeout");
        }

        // Connection teardown/drain also only covers probe-owned cleanups and
        // returns while the unrelated chat cleanup is still running; a fresh
        // connection registry can list immediately.
        let drain_started = Instant::now();
        timeout(Duration::from_millis(1500), registry.shutdown_shared())
            .await
            .expect("connection drain waited for unrelated chat cleanup");
        assert!(
            drain_started.elapsed() < Duration::from_millis(1200),
            "connection drain was held by unrelated chat cleanup"
        );
        assert!(
            process_running(stubborn_pid),
            "chat cleanup should still be in grace after connection drain"
        );

        let reconnected = Arc::new(TargetRegistry::new("env_pair", effective_account(), vec![]));
        let new_coordinator = Arc::new(TargetProbeCoordinator::new(reconnected.instance_count()));
        let (new_outbound, mut new_rx) = mpsc::channel(8);
        let mut new_tasks = JoinSet::new();
        assert!(new_coordinator.dispatch(
            Arc::clone(&reconnected),
            list_request("req_reconnect_list"),
            new_outbound.clone(),
            conn_rx.clone(),
            Instant::now() + Duration::from_secs(3),
            &mut new_tasks,
        ));
        let listed = timeout(Duration::from_secs(1), async {
            loop {
                let response = parse_response(new_rx.recv().await.unwrap());
                if response.request_id == "req_reconnect_list" {
                    break response;
                }
            }
        })
        .await
        .expect("reconnected list timeout");
        assert!(listed.ok, "{listed:?}");
        while !new_tasks.is_empty() {
            let _ = timeout(Duration::from_secs(2), new_tasks.join_next())
                .await
                .expect("list task join timeout");
        }
        reconnected.shutdown_shared().await;
        new_coordinator.close();

        // Let the real chat cleanup finish so no fixture process remains.
        wait_until(
            "unrelated chat cleanup convergence",
            || !process_running(stubborn_pid),
            Duration::from_secs(8),
        )
        .await;
    }
}
