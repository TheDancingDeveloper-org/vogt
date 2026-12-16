//! SQLite storage. Ports `src/vogt/storage/sqlite/`.

pub mod bootstrap_store;
pub mod connection;
pub mod embedded;
pub mod instance_store;
pub mod migrator;
mod query;
mod session_messages;
mod triage;

use std::path::{Path, PathBuf};

/// `config.DECLARED_DB_NAME`.
pub const DECLARED_DB_NAME: &str = "declared.sqlite3";
/// `config.OBSERVED_DB_NAME`.
pub const OBSERVED_DB_NAME: &str = "observed.sqlite3";

pub fn declared_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DECLARED_DB_NAME)
}

pub fn observed_path(data_dir: &Path) -> PathBuf {
    data_dir.join(OBSERVED_DB_NAME)
}

pub mod declared;
pub mod observed;
