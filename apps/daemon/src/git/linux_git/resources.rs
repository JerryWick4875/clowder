//! One bounded Linux observation. No process enumeration or Git commands.
use super::*;
use clowder_protocol::{ResourceSample, WorktreePermit, WorktreeProbe};
use std::io::Read;

impl GitService {
    pub fn sample_resources(
        &self,
        local: &WorktreePermit,
        probe: &WorktreeProbe,
        generation: Option<u64>,
    ) -> Option<ResourceSample> {
        let _slot = self.concurrency.try_acquire(&local.session_id)?;
        self.verify_probe(local, probe, generation)?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let cancel = AtomicBool::new(false);
        // Validate the same directory proofs as inspection without making a
        // private copy of Git objects. The resulting handle cannot run Git.
        let WorktreeState::Clean((repo, project, head)) =
            binding::pin_with(local, deadline, &cancel, |_, _, _, _| Ok(()))?
        else {
            return None;
        };
        let (total, idle) = cpu_ticks()?;
        std::thread::sleep(Duration::from_millis(100));
        let (end, idle_end) = cpu_ticks()?;
        let percent = idle_end
            .checked_sub(idle)?
            .checked_mul(100)?
            .checked_div(end.checked_sub(total)?)?;
        let memory = prefix("/proc/meminfo")?;
        let available = memory
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))?;
        let memory_kib = available.strip_suffix(" kB")?.trim().parse().ok()?;
        let disk_kib = available_kib(repo.workspace_fd.as_fd())?;
        let sampled_ms = std::time::UNIX_EPOCH
            .elapsed()
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        let sample = ResourceSample {
            sampled_ms,
            cpu_idle_percent: percent.try_into().ok()?,
            memory_kib,
            disk_kib,
        };
        #[cfg(test)]
        if let Some(hook) = &self.after_validate_hook {
            hook();
        }
        repo.reverify_before_exec(&cancel).ok()?;
        verify_file_snapshot(
            repo.gitdir_fd.as_fd(),
            "HEAD",
            repo.gitdir_dev,
            MAX_POINTER_FILE_BYTES,
            &head,
            GitOpError::InvalidGitMetadata,
        )
        .ok()?;
        self.verify_probe(local, probe, generation)?;
        project.verify_unchanged().ok()?;
        // Inode and path checks alone do not detect chmod or chown.
        binding::verify_directory(local, repo.workspace_fd.as_fd(), 1)?;
        binding::verify_directory(local, repo.gitdir_fd.as_fd(), 2)?;
        binding::verify_directory(local, repo.commondir_fd.as_fd(), 3)?;
        binding::verify_directory(local, project.fd(), 0)?;
        (Instant::now() < deadline && sample.valid_at(sampled_ms)).then_some(sample)
    }
}

fn prefix(path: &str) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(512)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn cpu_ticks() -> Option<(u64, u64)> {
    let stat = prefix("/proc/stat")?;
    let mut fields = stat.split_once('\n')?.0.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // Guest time is already included in user and nice ticks.
    let mut ticks = [0u64; 8];
    for value in &mut ticks {
        *value = fields.next()?.parse().ok()?;
    }
    Some((
        ticks.into_iter().try_fold(0u64, u64::checked_add)?,
        ticks[3],
    ))
}

fn available_kib(dir: BorrowedFd<'_>) -> Option<u64> {
    let mut output = std::mem::MaybeUninit::uninit();
    // SAFETY: dir stays open and the output points to writable statvfs storage.
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), output.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fstatvfs initialized the struct on success.
    let stats = unsafe { output.assume_init() };
    Some(stats.f_bavail.checked_mul(stats.f_frsize)? / 1024)
}
