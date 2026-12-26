#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, DirBuilder, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{TryRng, rngs::SysRng};
use subtle::ConstantTimeEq;
use tracing::{info, warn};

use crate::error::KeyError;

const FILE_NAME: &str = "test-key";
const MAX_KEY_FILE_BYTES: u64 = 1024;
const KEY_LEN: usize = 43;

pub fn valid_format(bytes: &[u8]) -> bool {
    bytes.len() == KEY_LEN
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    // Atomic replacements can have identical lengths and timestamps.
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    mode: u32,
}

impl Stamp {
    fn new(meta: &Metadata) -> io::Result<Self> {
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            inode: meta.ino(),
            #[cfg(unix)]
            mode: meta.mode() & 0o7777,
        })
    }
}

struct Snapshot {
    key: String,
    stamp: Stamp,
}

impl Snapshot {
    fn load(path: &Path) -> Result<Self, KeyError> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = match options.open(path) {
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(KeyError::Invalid),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(KeyError::Missing),
            // Some special files (e.g. Unix sockets) cannot be opened at all.
            Err(_) if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) => {
                return Err(KeyError::Invalid);
            }
            result => result?,
        };
        // Always snapshot the open descriptor, even if rotation races this read.
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(KeyError::Invalid);
        }
        #[cfg(unix)]
        let meta = if meta.mode() & 0o7777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            warn!("tightened test key file permissions to 0600");
            file.metadata()?
        } else {
            meta
        };
        let mut bytes = Vec::new();
        file.take(MAX_KEY_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(KeyError::Invalid);
        }
        let key = std::str::from_utf8(&bytes)
            .map_err(|_| KeyError::Invalid)?
            .trim_end();
        if !valid_format(key.as_bytes()) {
            return Err(KeyError::Invalid);
        }
        Ok(Self {
            key: key.to_owned(),
            stamp: Stamp::new(&meta)?,
        })
    }
}

pub struct KeyStore {
    path: PathBuf,
    current: Mutex<Snapshot>,
}

impl KeyStore {
    pub fn ensure(dir: &Path) -> Result<Self, KeyError> {
        let path = dir.join(FILE_NAME);
        let snapshot = match Snapshot::load(&path) {
            Err(KeyError::Missing) => {
                Self::rotate(dir)?;
                info!("generated new test key file at {}", path.display());
                Snapshot::load(&path)?
            }
            result => result?,
        };
        Ok(Self {
            path,
            current: Mutex::new(snapshot),
        })
    }

    pub fn show(dir: &Path) -> Result<String, KeyError> {
        Ok(Snapshot::load(&dir.join(FILE_NAME))?.key)
    }

    pub fn rotate(dir: &Path) -> Result<String, KeyError> {
        let mut bytes = [0u8; 32];
        SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| KeyError::Random)?;
        let key = URL_SAFE_NO_PAD.encode(bytes);
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.recursive(true).create(dir)?;

        let mut tmp = tempfile::Builder::new()
            .prefix(".test-key.")
            .tempfile_in(dir)?;
        #[cfg(unix)]
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(key.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(FILE_NAME)).map_err(|e| e.error)?;
        Ok(key)
    }

    fn refresh(&self, current: &mut Snapshot) -> Result<(), KeyError> {
        if Stamp::new(&fs::symlink_metadata(&self.path)?)? != current.stamp {
            *current = Snapshot::load(&self.path)?;
        }
        Ok(())
    }

    pub fn verify(&self, candidate: &[u8]) -> bool {
        if candidate.len() != KEY_LEN {
            return false;
        }
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = self.refresh(&mut current) {
            warn!(%error, "could not reload test key, retaining previous key");
        }
        bool::from(current.key.as_bytes().ct_eq(candidate))
    }
}
