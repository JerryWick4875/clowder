//! Secure profile storage and HTTP client primitives for the Clowder CLI.
pub mod args;
pub mod github;
pub mod http;
pub mod interaction;
pub mod profile;
pub mod query;
pub mod recovery;
pub mod stop;
pub mod submit;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NETWORK: i32 = 3;
pub const EXIT_AUTH: i32 = 4;
pub const EXIT_DEVICE: i32 = 5;
