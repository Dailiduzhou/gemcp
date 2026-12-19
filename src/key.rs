#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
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
}

impl Stamp {
    fn new(meta: &Metadata) -> io::Result<Self> {
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            inode: meta.ino(),
        })
    }
}

struct Snapshot {
    key: String,
    stamp: Stamp,
}

impl Snapshot {
    fn load(path: &Path) -> Result<Self, KeyError> {
        let mut file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(KeyError::Missing),
            result => result?,
        };
        // Always snapshot the open descriptor, even if rotation races this read.
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(KeyError::Invalid);
        }
        #[cfg(unix)]
        if meta.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            warn!("tightened test key file permissions to 0600");
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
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

        let tmp = dir.join("test-key.tmp");
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.write(true).create_new(true).open(&tmp)?;
        let result = (|| -> io::Result<()> {
            file.write_all(key.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, dir.join(FILE_NAME))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        Ok(key)
    }

    fn refresh(&self, current: &mut Snapshot) -> Result<(), KeyError> {
        if Stamp::new(&fs::metadata(&self.path)?)? != current.stamp {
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
