//! Shared HTTPS client construction for device flow and read-only queries.
use crate::profile;
use reqwest::{Certificate, Client};
use std::time::Duration;

/// Builds the ADR-0025 client: HTTPS origin only, redirects disabled, 5 second
/// connect timeout, 15 second request timeout, optional CA override. Every
/// construction failure is collapsed to `client_init_failed` by callers so the
/// machine-readable error contract stays stable.
pub fn client(
    profile: &profile::Profile,
    ca_override: Option<&str>,
) -> Result<Client, &'static str> {
    profile::validate_server(&profile.server).map_err(|_| "client_init_failed")?;
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15));
    if let Some(path) = ca_override.or(profile.ca_cert.as_deref()) {
        let bytes = std::fs::read(path).map_err(|_| "client_init_failed")?;
        builder = builder
            .add_root_certificate(Certificate::from_pem(&bytes).map_err(|_| "client_init_failed")?);
    }
    builder.build().map_err(|_| "client_init_failed")
}
