//! Diagnostics go to a log file, never stdout: the terminal UI owns stdout and a
//! desktop webview owns neither.

use std::{
    fs::OpenOptions,
    io,
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use tracing_subscriber::EnvFilter;

/// Default log file name inside a data directory.
pub const LOG_FILE: &str = "chat.log";

/// Path of the log file for a data directory.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOG_FILE)
}

/// Append `tracing` output to `path`, honouring `RUST_LOG` (default `info`).
/// The parent directory is created if missing, so a first desktop launch with a
/// fresh app-data directory still gets a log file.
pub fn init_logging(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    tracing_subscriber::fmt()
        .with_writer(file)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .try_init()
        .map_err(|error| io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_path_is_inside_the_data_dir() {
        assert_eq!(
            log_path(Path::new("data/bob")),
            PathBuf::from("data/bob/chat.log")
        );
    }

    #[test]
    fn init_logging_creates_an_owner_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(LOG_FILE);
        // Idempotent enough for a test: `try_init` only fails once a global
        // subscriber already exists, which this process has not installed yet.
        init_logging(&path).expect("logging initialised");
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
