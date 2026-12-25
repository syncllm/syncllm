pub mod adapters;
pub mod apply;
pub mod auth;
pub mod client;
pub mod config;
pub mod embed;
pub mod error;
pub mod eval;
pub mod http;
pub mod mcp;
pub mod memory;
pub mod ops;
pub mod skills;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();
