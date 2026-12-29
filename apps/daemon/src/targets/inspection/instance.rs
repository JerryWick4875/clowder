//! Keep the verified image and directories pinned until the job closes.
use super::{
    WindowsState, job::Job, launch_directory, opencode, parse, paths, storage::pinned, within,
};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::ptr::null_mut;
use std::sync::Arc;
use windows_sys::Win32::{
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    System::SystemInformation::GetWindowsDirectoryW,
};

const BINARY: &str = "请使用已核实的官方 OpenCode 2.5.1 Windows x64 原生程序，文件大小或摘要不符。";
const PRIVATE: &str = "请核对实例程序、工作目录和根目录的私有权限及路径。";
const CATALOG: &str = "请在合成目录内指定有效的 OpenCode 实例 JSON 文件。";

pub struct WindowsOpenCode {
    job: Job,
    _pins: Vec<File>,
    home: String,
    password: String,
}

impl WindowsState {
    pub async fn launch_opencode(
        self: Arc<Self>,
        scope: &str,
        config: &str,
    ) -> Result<WindowsOpenCode, &'static str> {
        if !super::local_path(scope) || !within(config, scope) {
            return Err(CATALOG);
        }
        let account = &self.account;
        let mut pins = pinned(account, scope, false).ok_or(PRIVATE)?;
        let catalog = pinned(account, config, true).ok_or(CATALOG)?;
        let def = parse(catalog.last().ok_or(CATALOG)?, self.account(), scope)?;
        let work = launch_directory(&def, &self.path)?;
        let binary = def.binary.to_str().ok_or("binary")?;
        let root = def.root.to_str().ok_or("root")?;
        for dir in [
            root,
            work,
            def.binary
                .parent()
                .and_then(|p| p.to_str())
                .ok_or("binary")?,
        ] {
            pins.extend(pinned(account, dir, false).ok_or(PRIVATE)?);
        }
        let (files, ids) = paths::snapshot(scope, &def)?;
        let image = files.last().ok_or(BINARY)?;
        if !account.permits(image, true, true) {
            return Err(PRIVATE);
        }
        let source = image.try_clone().map_err(|_| BINARY)?;
        tokio::task::spawn_blocking(move || verify_image(source))
            .await
            .map_err(|_| BINARY)??;
        pins.extend(files);

        let home = format!(r"{root}\run-{}", random()?);
        let password = random()?;
        let settings = |key| match std::env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err("LiteLLM 设置无效。"),
        };
        let env = opencode::environment(
            &system_root()?,
            &home,
            &password,
            settings("LITELLM_BASE_URL")?.as_deref(),
            settings("LITELLM_API_KEY")?.as_deref(),
        )?;
        self.directory()?;
        if paths::snapshot(scope, &def)?.1 != ids {
            return Err(PRIVATE);
        }
        account
            .create_home(&home)
            .ok_or("无法新建 OpenCode 私有运行目录。")?;
        pins.extend(pinned(account, &home, false).ok_or(PRIVATE)?);
        for dir in [
            "roaming", "local", "config", "cache", "data", "state", "tmp",
        ] {
            let path = format!(r"{home}\{dir}");
            std::fs::create_dir(&path).map_err(|_| PRIVATE)?;
            pins.extend(pinned(account, &path, false).ok_or(PRIVATE)?);
        }
        if paths::snapshot(scope, &def)?.1 != ids {
            return Err(PRIVATE);
        }
        let job = Job::spawn(binary, "serve --hostname 127.0.0.1 --port 0", work, &env)?;
        Ok(WindowsOpenCode {
            job,
            _pins: pins,
            home,
            password,
        })
    }
}

fn verify_image(mut file: File) -> Result<(), &'static str> {
    const HASH: &str = "d0861603553b7c5d247c7ade3b012cfada9214fd3d12b48dc43c64299e33b049";
    if file.metadata().map_err(|_| BINARY)?.len() != 276_450_696 {
        return Err(BINARY);
    }
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).map_err(|_| BINARY)?;
    if format!("{:x}", digest.finalize()) != HASH {
        return Err(BINARY);
    }
    Ok(())
}

fn random() -> Result<String, &'static str> {
    let mut bytes = [0u8; 24];
    // SAFETY: the system provider writes exactly this many bytes.
    if unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } != 0
    {
        return Err("无法生成 OpenCode 临时随机值。");
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn system_root() -> Result<String, &'static str> {
    let mut path = [0; 260];
    // SAFETY: writable UTF-16 buffer with capacity in code units.
    let n = unsafe { GetWindowsDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    let error = "无法核对 Windows 系统目录。";
    if n == 0 || n >= path.len() {
        return Err(error);
    }
    String::from_utf16(&path[..n]).map_err(|_| error)
}

impl WindowsOpenCode {
    pub async fn wait_ready(&self) -> Result<(), &'static str> {
        use super::loopback;
        use tokio::time::{Duration, sleep, timeout};
        timeout(Duration::from_secs(30), async {
            while self.job.running() {
                if let Some(port) = loopback::listener(self.job.pid)? {
                    let info = loopback::info(&self.job, port, &self.password).await?;
                    opencode::verify_info(&info, self.job.pid, port, &self.home)?;
                    if self.job.running() {
                        return Ok(());
                    }
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
            Err("OpenCode 启动后意外退出。")
        })
        .await
        .map_err(|_| "OpenCode 启动超时，无法确认就绪。")?
    }
    pub fn running(&self) -> bool {
        self.job.running()
    }
    pub fn shutdown(self) -> Result<(), &'static str> {
        self.job.shutdown()
    }
}

#[cfg(test)]
#[tokio::test]
async fn wrong_executable_is_refused_before_creating_instance_state() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    for dir in ["state", "work", "runtime"] {
        std::fs::create_dir(path.join(dir)).unwrap();
    }
    let state = std::sync::Arc::new(
        super::WindowsState::open(path.join("state").to_str().unwrap()).unwrap(),
    );
    let config = path.join("instance.json");
    let exe = path.join("opencode.exe");
    std::fs::write(&exe, b"wrong").unwrap();
    std::fs::write(
        &config,
        serde_json::json!({"instances":[{
            "id":"test", "system_account":state.account(), "binary":exe,
            "root":path.join("runtime"), "allowed_directories":[path.join("work")]
        }]})
        .to_string(),
    )
    .unwrap();
    let result = state
        .launch_opencode(path.to_str().unwrap(), config.to_str().unwrap())
        .await;
    assert!(matches!(result, Err(BINARY)));
    assert_eq!(std::fs::read_dir(path.join("runtime")).unwrap().count(), 0);
}
