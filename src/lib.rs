pub mod embed;
pub mod eval;
pub mod memory;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();
