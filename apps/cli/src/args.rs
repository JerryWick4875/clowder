//! Shared strict flag parsing for CLI commands.
use std::collections::BTreeMap;

/// Parses positional arguments and `--flag value` options. Unknown flags,
/// duplicate flags, and flags whose value looks like another flag are rejected;
/// callers intentionally collapse every error to `invalid_arguments` (exit 2)
/// so the machine-readable error contract stays stable.
pub fn parse_args(
    args: &[String],
    allowed: &[&str],
) -> Result<(Vec<String>, BTreeMap<String, String>), &'static str> {
    let mut positionals = Vec::new();
    let mut flags = BTreeMap::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(name) = arg.strip_prefix("--") {
            if !allowed.contains(&name) || flags.contains_key(name) {
                return Err("invalid_arguments");
            }
            let value = args
                .get(index + 1)
                .filter(|value| !value.starts_with("--"))
                .ok_or("invalid_arguments")?;
            flags.insert(name.to_owned(), value.clone());
            index += 2;
        } else {
            positionals.push(arg.clone());
            index += 1;
        }
    }
    Ok((positionals, flags))
}
