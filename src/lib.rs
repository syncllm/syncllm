pub mod memory;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();
