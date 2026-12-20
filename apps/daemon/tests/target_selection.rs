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
            "id": "opencode-work", "tool": "opencode", "binary": "/bin/sh",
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
            {"id": "a", "binary": "/bin/sh", "root": "/tmp/a"},
            {"id": "a", "binary": "/bin/sh", "root": "/tmp/b"}
        ]}),
    );
    assert!(load_instances(&duplicate).is_err());

    let unknown_tool = write(
        "unknown.json",
        json!({"instances": [{"id": "a", "tool": "shell", "binary": "/bin/sh", "root": "/tmp/a"}]}),
    );
    assert!(load_instances(&unknown_tool).is_err());

    let relative = write(
        "relative.json",
        json!({"instances": [{"id": "a", "binary": "/bin/sh", "root": "relative/root"}]}),
    );
    assert!(load_instances(&relative).is_err());

    for unsafe_id in [".", ".."] {
        let path = write(
            &format!("unsafe-{unsafe_id}.json"),
            json!({"instances": [{
                "id": unsafe_id, "binary": "/bin/sh",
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
            binary: "/bin/sh".into(),
            root: work.path().join("root-work"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "other-account".into(),
            tool: "opencode".into(),
            binary: "/bin/sh".into(),
            root: work.path().join("root-other"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(other_account()),
        },
        InstanceDef {
            id: "missing".into(),
            tool: "opencode".into(),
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
            binary: executable,
            root: work.path().join("root-ok"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "owner-no-exec".into(),
            tool: "opencode".into(),
            binary: no_owner_exec,
            root: work.path().join("root-owner"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "no-exec".into(),
            tool: "opencode".into(),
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
            "binary": "/bin/sh",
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
            "binary": "/bin/sh",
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
