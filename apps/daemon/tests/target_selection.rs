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
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let work = TempDir::new().unwrap();
    let instance = format!("mcp-cleanup-test-{}", std::process::id());
    let location = "/workspace/cleanup-location-a";
    let other_location = "/workspace/cleanup-location-b";
    let make_tree = |name: &str| -> (std::path::PathBuf, std::path::PathBuf) {
        let pid_file = work.path().join(format!("{name}.pid"));
        let script = work.path().join(format!("{name}-tree.sh"));
        // The leader and its `setsid` child ignore SIGTERM, and the child lives
        // in its own process group like OpenCode's MCP children (V04 #8).
        let body = format!(
            "#!/bin/sh\ntrap '' TERM\nsetsid sh -c 'trap \"\" TERM; sleep 30' &\necho $! > '{}'\nsleep 30\n",
            pid_file.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, pid_file)
    };
    let (script_a, pid_file_a) = make_tree("location-a");
    let (script_b, _pid_file_b) = make_tree("location-b");
    let wait_pid = |pid_file: &std::path::Path| -> u32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("pid file was not written: {}", pid_file.display());
    };
    let spawn_tree = |script: &std::path::Path, server: &str, loc: &str| {
        Command::new(script)
            .env("CLOWDER_MCP_INSTANCE", &instance)
            .env("CLOWDER_MCP_LOCATION", mcp_location_marker(loc))
            .env("CLOWDER_MCP_SERVER", server)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut tree_a = spawn_tree(&script_a, "tree", location);
    let leader_a = tree_a.id();
    let child_a = wait_pid(&pid_file_a);
    let mut tree_b = Command::new(&script_b)
        .env("CLOWDER_MCP_INSTANCE", &instance)
        .env("CLOWDER_MCP_LOCATION", mcp_location_marker(other_location))
        .env("CLOWDER_MCP_SERVER", "tree")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let leader_b = tree_b.id();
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
    assert!(pid_alive(bystander.id()));

    // S1: a matched process that inherited a pgid whose leader is NOT in the
    // tree is signalled by pid only; the unmatched group leader stays alive.
    let guarded_pid_file = work.path().join("guarded.pid");
    let leader_script = work.path().join("unmatched-pgid-leader.sh");
    let leader_body = format!(
        "#!/bin/sh\nsetsid sh -c 'CLOWDER_MCP_INSTANCE={instance} CLOWDER_MCP_LOCATION={marker} CLOWDER_MCP_SERVER=guarded sleep 30 & echo $! > {pid_file}; sleep 30'\n",
        marker = mcp_location_marker(location),
        pid_file = guarded_pid_file.display()
    );
    std::fs::write(&leader_script, leader_body).unwrap();
    std::fs::set_permissions(&leader_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut pgid_leader = Command::new(&leader_script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if guarded_pid_file.exists()
            && std::fs::read_to_string(&guarded_pid_file)
                .unwrap()
                .trim()
                .parse::<u32>()
                .is_ok()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let matched_child: u32 = std::fs::read_to_string(&guarded_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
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
    let _ = pgid_leader.kill();
    let _ = pgid_leader.wait();

    // Whole-instance cleanup (shutdown path) removes every location for the
    // same instance: location B's tree goes away now.
    let report = cleanup_mcp_processes(&instance, None, None, Duration::from_millis(500));
    assert!(report.matched.contains(&leader_b), "{report:?}");
    assert!(report.residual.is_empty());
    let _ = tree_b.wait();
    assert!(!pid_alive(leader_b));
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
        version, 4,
        "Daemon chat.sqlite schema is v4; references are part of the strict schema"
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
