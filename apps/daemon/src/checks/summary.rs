//! Treat output as untrusted observations. Only fixed names and bounded
//! counters leave this module. No output text can confer a successful exit.
use clowder_protocol::{CheckSummary, Suite, check_step};
use std::io::Read;

pub(super) fn read(mut stream: impl Read) -> std::io::Result<CheckSummary> {
    const LIMIT: u64 = 2 * 1024 * 1024;
    let mut bytes = Vec::new();
    stream.by_ref().take(LIMIT + 1).read_to_end(&mut bytes)?;
    // Always drain the merged pipe, even after the summary budget runs out.
    std::io::copy(&mut stream, &mut std::io::sink())?;
    let mut report = CheckSummary {
        incomplete: bytes.len() > LIMIT as usize,
        ..Default::default()
    };
    let mut step = None;
    for line in String::from_utf8_lossy(&bytes).lines().map(str::trim) {
        if let Some(text) = line.strip_prefix("==> ") {
            step = check_step(text);
            if step.is_none() {
                report.incomplete = true;
            }
        } else if let Some(text) = line.strip_prefix("FAIL: ") {
            if check_step(text).is_some() {
                report.first_failure.get_or_insert_with(|| text.to_owned());
            }
            report.incomplete = true;
        } else if line.starts_with("SKIP: ") {
            report.incomplete = true;
        } else if let Some((unit, command)) = step {
            let parsed = match command {
                "cargo test" if line.starts_with("test result: ") => rust_counts(line),
                "npm run test" if line.starts_with("Tests ") => vitest_counts(line),
                _ => continue,
            };
            if let Some(counts) = parsed
                && add(&mut report, unit, counts).is_some()
            {
                continue;
            }
            report.incomplete = true;
        }
    }
    Ok(report)
}

fn add(report: &mut CheckSummary, unit: &str, [pass, fail, skip]: [u32; 3]) -> Option<()> {
    let suite = if let Some(existing) = report.suites.iter_mut().find(|s| s.unit == unit) {
        existing
    } else {
        report.suites.push(Suite {
            unit: unit.into(),
            ..Default::default()
        });
        report.suites.last_mut()?
    };
    suite.passed = suite.passed.checked_add(pass)?;
    suite.failed = suite.failed.checked_add(fail)?;
    suite.ignored = suite.ignored.checked_add(skip)?;
    Some(())
}

fn rust_counts(line: &str) -> Option<[u32; 3]> {
    let mut parts = line
        .strip_prefix("test result: ")?
        .split_once(". ")?
        .1
        .split("; ");
    let mut count = |suffix| parts.next()?.strip_suffix(suffix)?.parse::<u32>().ok();
    let values = [count(" passed")?, count(" failed")?, count(" ignored")?];
    (count(" measured")? == 0 && count(" filtered out")? == 0).then_some(values)
}

fn vitest_counts(line: &str) -> Option<[u32; 3]> {
    let (values, total) = line.strip_prefix("Tests ")?.trim().rsplit_once(" (")?;
    let mut counts = [0u32; 3];
    for value in values.split(" | ") {
        let (n, label) = value.split_once(' ')?;
        let field = match label {
            "passed" => 0,
            "failed" => 1,
            "skipped" | "todo" => 2,
            _ => return None,
        };
        counts[field] = counts[field].checked_add(n.parse().ok()?)?;
    }
    let sum = counts.into_iter().try_fold(0u32, u32::checked_add)?;
    (sum == total.strip_suffix(')')?.parse::<u32>().ok()?).then_some(counts)
}
