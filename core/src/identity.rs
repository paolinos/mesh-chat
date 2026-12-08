//! Local identity: the ed25519 key file is the single source of truth for the
//! `PeerId`, shared by every frontend.

use std::{
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use libp2p::identity::Keypair;

/// Default key file name inside a data directory.
pub const IDENTITY_FILE: &str = "identity.key";

/// Path of the identity file for a data directory.
pub fn identity_path(data_dir: &Path) -> PathBuf {
    data_dir.join(IDENTITY_FILE)
}

/// Create a file with owner-only permissions from the start (no write-then-chmod window).
fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// Load the ed25519 key from `path`, creating it on first run.
/// The file is authoritative for the PeerId; the database row comes in phase 3.
pub fn load_or_create_identity(path: &Path) -> io::Result<Keypair> {
    match fs::read(path) {
        Ok(bytes) => Keypair::from_protobuf_encoding(&bytes)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string())),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let keypair = Keypair::generate_ed25519();
            let bytes = keypair
                .to_protobuf_encoding()
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_new_private(path, &bytes)?;
            Ok(keypair)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_file_is_created_then_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(IDENTITY_FILE);

        let first = load_or_create_identity(&path).unwrap();
        assert!(path.exists());
        let second = load_or_create_identity(&path).unwrap();
        assert_eq!(first.public().to_peer_id(), second.public().to_peer_id());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn identity_path_is_inside_the_data_dir() {
        assert_eq!(
            identity_path(Path::new("data/alice")),
            PathBuf::from("data/alice/identity.key")
        );
    }

    #[test]
    fn corrupt_identity_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(IDENTITY_FILE);
        fs::write(&path, b"definitely not a protobuf keypair").unwrap();
        assert!(load_or_create_identity(&path).is_err());
    }
}
