//! Clowder Server library: local account initialization and same-origin Web service.

pub mod auth;
mod chat_references;
pub mod cli;
pub mod config;
pub mod db;
pub mod delegation;
pub mod delegation_db;
pub mod error;
pub mod init;
pub mod limiter;
pub mod pairing;
pub mod presence;
pub mod server;
pub mod targets;
pub mod tls;
pub mod token;
pub mod web;
