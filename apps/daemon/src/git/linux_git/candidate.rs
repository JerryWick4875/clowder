//! Compare one bound base with the tip inspected in the same private Git directory.
use super::*;
use clowder_protocol::{
    CandidateDiff, CandidateFile, CandidatePatch, WorktreePermit, WorktreeProbe, WorktreeVersion,
};

impl GitService {
    pub async fn candidate_diff(
        &self,
        local: &WorktreePermit,
        probe: WorktreeProbe,
        generation: Option<u64>,
        base: WorktreeVersion,
    ) -> Option<CandidateDiff> {
        self.verify_probe(local, &probe, generation)?;
        if !base.valid() {
            return None;
        }
        let slot = self.concurrency.try_acquire(&local.session_id)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancelled.clone());
        let deadline = Instant::now() + self.request_timeout;
        let permit = local.clone();
        let job = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let WorktreeState::Clean((version, repo)) =
                binding::inspect_snapshot(&permit, deadline, &cancelled, None)?
            else {
                return None;
            };
            let diff = compare(&repo, &base, version, deadline, &cancelled)?;
            diff.valid_for(&base).then_some(diff)
        });
        let diff = tokio::time::timeout(self.request_timeout, job)
            .await
            .ok()?
            .ok()??;
        self.verify_probe(local, &probe, generation)?;
        Some(diff)
    }
}

fn compare(
    repo: &ValidatedGitRepo,
    base: &WorktreeVersion,
    version: WorktreeVersion,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Option<CandidateDiff> {
    if !version.valid() || base.head.len() != version.head.len() {
        return None;
    }
    let run = |args: &[&str]| {
        let args = std::iter::once("--no-replace-objects")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect::<Vec<_>>();
        let result = run_git_command(
            Path::new(DEFAULT_GIT_BINARY),
            repo,
            &args,
            GIT_DIFF_MAX_BYTES,
            deadline,
            cancelled,
            #[cfg(test)]
            None,
        )
        .ok()?;
        if result.truncated_output || result.stdout.len() > GIT_DIFF_MAX_BYTES {
            return Some(None);
        }
        (result.exit_code == Some(0)).then_some(Some(result.stdout))
    };
    for v in [base, &version] {
        let tree = run(&["rev-parse", "--verify", &format!("{}^{{tree}}", v.head)])??;
        if tree != format!("{}\n", v.tree).as_bytes() {
            return None;
        }
    }
    run(&["merge-base", "--is-ancestor", &base.head, &version.head])??;
    let diff = |kind| {
        run(&[
            "diff",
            kind,
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=dirty",
            &base.head,
            &version.head,
            "--",
        ])
    };
    let limited = || CandidateDiff {
        version: version.clone(),
        files: Vec::new(),
        patch: CandidatePatch::ListLimit,
    };
    let Some(listing) = diff("--numstat")? else {
        return Some(limited());
    };
    let mut files = Vec::new();
    for line in std::str::from_utf8(&listing).ok()?.split_terminator('\0') {
        if files.len() == clowder_protocol::GIT_STATUS_MAX_ENTRIES {
            return Some(limited());
        }
        let (added, rest) = line.split_once('\t')?;
        let (removed, path) = rest.split_once('\t')?;
        files.push(CandidateFile {
            path: path.into(),
            binary: added == "-" && removed == "-",
        });
    }
    let patch = match diff("--patch")? {
        None => CandidatePatch::TooLarge,
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => CandidatePatch::Text(text),
            _ => CandidatePatch::NonText,
        },
    };
    Some(CandidateDiff {
        version,
        files,
        patch,
    })
}
