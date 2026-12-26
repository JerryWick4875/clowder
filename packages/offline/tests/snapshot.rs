use clowder_offline::{check, snapshot_arg};
use std::path::Path;
use std::process::ExitCode;

#[test]
fn requires_one_explicit_absolute_path() {
    for args in [
        &[][..],
        &["--snapshot", "chat.sqlite"],
        &["--other", "/cold/chat.sqlite"],
        &["--snapshot", "/cold/chat.sqlite", "--snapshot", "/other"],
    ] {
        assert!(snapshot_arg(args.iter().map(Into::into)).is_none());
    }
    let valid = ["--snapshot", "/cold/chat.sqlite"];
    assert_eq!(
        snapshot_arg(valid.into_iter().map(Into::into)).as_deref(),
        Some(Path::new(valid[1]))
    );
}

#[test]
fn refuses_ambiguous_paths_before_validation() {
    for path in ["clowder.db", "/cold/../clowder.db", "/cold/other.db"] {
        assert_eq!(
            check(Path::new(path), "clowder.db", |_| panic!(
                "unexpected validation"
            )),
            ExitCode::FAILURE
        );
    }
}
