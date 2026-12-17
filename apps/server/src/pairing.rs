use crate::auth;

/// Maximum Unicode scalar count for user-supplied device and system account labels.
pub const MAX_LABEL_CHARS: usize = 128;

fn valid_label(value: &str, allow_spaces: bool) -> bool {
    let chars = value.chars().count();
    if !(1..=MAX_LABEL_CHARS).contains(&chars) || value.trim().is_empty() {
        return false;
    }
    !value
        .chars()
        .any(|ch| ch.is_control() || (!allow_spaces && ch.is_whitespace()))
}

/// Device label shown to the logged-in user for confirmation before approval.
pub fn is_valid_device_name(value: &str) -> bool {
    valid_label(value, true)
}

/// Operating system account label shown to the logged-in user before approval.
pub fn is_valid_system_account(value: &str) -> bool {
    valid_label(value, false)
}

/// Opaque, non-secret identifier for a pairing invitation.
pub fn generate_invitation_id() -> String {
    let token = auth::generate_token();
    format!("inv_{}", &token[..16])
}

/// Opaque, stable identifier for a paired environment.
pub fn generate_environment_id() -> String {
    let token = auth::generate_token();
    format!("env_{}", &token[..16])
}

/// Short-lived random invitation proof (256 bits, base64url).
pub fn generate_invitation_code() -> String {
    auth::generate_token()
}

/// Independent revocable daemon credential (256 bits, base64url).
pub fn generate_credential() -> String {
    auth::generate_token()
}
