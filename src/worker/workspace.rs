//! Pin the workspace and descend one component at a time. Canonicalization
//! checks the requested destination; descriptor-relative operations keep a
//! later symlink swap from redirecting the actual open or rename.
use std::{
    ffi::{CStr, CString},
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};

use super::tool::{
    Error::{self, *},
    Result,
};

pub(super) struct Workspace {
    pub root: PathBuf,
    dir: File,
}

pub(super) struct Target {
    parent: File,
    name: CString,
}

pub(super) struct Entry {
    pub path: String,
    pub directory: bool,
    pub size: u64,
}

pub(super) fn excluded(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".venv" | "__pycache__" | "dist" | "build"
    )
}

pub(super) fn relative(path: &str) -> Result<String> {
    if path.is_empty() {
        return Err(InvalidArguments);
    }
    if path.contains('\0')
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(OutsideWorkspace);
    }
    if path.len() > 4096 {
        return Err(TooLarge);
    }
    let clean = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    Ok(if clean.is_empty() { ".".into() } else { clean })
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => NotFound,
            io::ErrorKind::AlreadyExists => AlreadyExists,
            io::ErrorKind::IsADirectory => IsDirectory,
            io::ErrorKind::NotADirectory => NotRegularFile,
            _ if err.raw_os_error() == Some(libc::ELOOP) => NotRegularFile,
            _ => Internal,
        }
    }
}

fn component(bytes: &[u8]) -> Result<CString> {
    if bytes.contains(&b'/') || bytes == b".." {
        return Err(OutsideWorkspace);
    }
    CString::new(bytes).map_err(|_| OutsideWorkspace)
}

fn open_at(parent: &File, name: &CStr, flags: i32) -> Result<File> {
    open_with_mode(parent, name, flags, 0o644)
}

fn open_with_mode(parent: &File, name: &CStr, flags: i32, mode: libc::c_int) -> Result<File> {
    // SAFETY: name is a single NUL-terminated component, parent is borrowed
    // throughout, and a successful open transfers one new descriptor.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stat_at(parent: &File, name: &CStr) -> Result<libc::stat> {
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: fstatat initializes the stat buffer on success.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { info.assume_init() })
}

impl Workspace {
    pub fn new(path: &Path) -> io::Result<Self> {
        let root = path.canonicalize()?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)?;
        Ok(Self { root, dir })
    }

    fn directory(&self, relative: &Path) -> Result<File> {
        // Open "." separately so successive scans don't share a directory offset.
        let mut dir = open_at(&self.dir, c".", libc::O_DIRECTORY)?;
        for name in relative.iter() {
            if name == "." {
                continue;
            }
            dir = open_at(&dir, &component(name.as_bytes())?, libc::O_DIRECTORY)?;
        }
        Ok(dir)
    }

    /// Keep the directory pinned through fchdir in the child. No component
    /// may redirect the command, even to a different workspace directory.
    pub fn command_dir(&self, path: &str) -> Result<File> {
        let path = relative(path)?;
        let mut dir = self.dir.try_clone()?;
        for name in Path::new(&path).iter() {
            let name = component(name.as_bytes())?;
            match stat_at(&dir, &name)?.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(OutsideWorkspace),
                libc::S_IFDIR => dir = open_at(&dir, &name, libc::O_DIRECTORY)?,
                _ => return Err(InvalidArguments),
            }
        }
        Ok(dir)
    }

    /// Traversal roots must not follow links, even to another workspace directory.
    pub fn traversal(&self, path: &str) -> Result<bool> {
        let path = relative(path)?;
        let full = self.root.join(&path);
        if let Some(parent) = Path::new(&path).parent() {
            self.directory(parent)?;
        }
        let meta = fs::symlink_metadata(&full)?;
        if meta.is_symlink() {
            return Err(NotRegularFile);
        }
        if !full.canonicalize()?.starts_with(&self.root) {
            return Err(OutsideWorkspace);
        }
        if meta.is_dir() {
            self.directory(Path::new(&path))?;
            Ok(true)
        } else if meta.is_file() {
            Ok(false)
        } else {
            Err(NotRegularFile)
        }
    }

    pub fn target(&self, path: &str, write: bool) -> Result<Target> {
        let path = relative(path)?;
        if path == "." {
            return Err(IsDirectory);
        }
        let mut parent = self.root.clone();
        for part in Path::new(&path).parent().ok_or(OutsideWorkspace)?.iter() {
            parent.push(part);
            let meta = fs::symlink_metadata(&parent)?;
            parent = parent.canonicalize().map_err(|e| {
                if meta.is_symlink() {
                    NotRegularFile
                } else {
                    e.into()
                }
            })?;
            if !parent.starts_with(&self.root) {
                return Err(OutsideWorkspace);
            }
        }
        let full = parent.join(Path::new(&path).file_name().ok_or(OutsideWorkspace)?);
        let resolved = match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_symlink() && write => return Err(NotRegularFile),
            Ok(meta) if meta.is_symlink() => full.canonicalize().map_err(|_| NotRegularFile)?,
            Ok(_) if write => full,
            Ok(_) => full.canonicalize()?,
            Err(err) if write && err.kind() == io::ErrorKind::NotFound => full,
            Err(err) => return Err(err.into()),
        };
        let local = resolved
            .strip_prefix(&self.root)
            .map_err(|_| OutsideWorkspace)?;
        let parent = self.directory(local.parent().ok_or(IsDirectory)?)?;
        let name = component(local.file_name().ok_or(IsDirectory)?.as_bytes())?;
        let target = Target { parent, name };
        if target.mode()?.is_none() && !write {
            return Err(NotFound);
        }
        Ok(target)
    }

    pub fn entries(&self, path: &str) -> Result<Vec<Entry>> {
        if path.split('/').any(excluded) {
            return Ok(vec![]);
        }
        let dir = self.directory(Path::new(path))?;
        let mut entries = vec![];
        let stream = DirectoryStream::new(dir.try_clone()?)?;
        loop {
            // SAFETY: the stream is exclusively owned and the name is copied
            // before readdir invalidates the entry on its next call.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let Ok(s) = name.to_str() else { continue };
            if matches!(s, "." | "..") {
                continue;
            }
            let Ok(stat) = stat_at(&dir, name) else {
                continue;
            };
            let directory = match stat.st_mode & libc::S_IFMT {
                libc::S_IFREG => false,
                libc::S_IFDIR if !excluded(s) => true,
                _ => continue,
            };
            let mut name = if path == "." {
                s.into()
            } else {
                format!("{path}/{s}")
            };
            if directory {
                name.push('/');
            }
            entries.push(Entry {
                path: name,
                directory,
                size: stat.st_size as u64,
            });
        }
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    pub fn walk(&self, path: &str, mut visit: impl FnMut(&str) -> bool) -> Result<()> {
        let mut stack = self.entries(path)?;
        stack.reverse();
        while let Some(entry) = stack.pop() {
            if entry.directory {
                let children = self.entries(entry.path.trim_end_matches('/'))?;
                stack.extend(children.into_iter().rev());
            } else if !visit(&entry.path) {
                break;
            }
        }
        Ok(())
    }
}

struct DirectoryStream(*mut libc::DIR);

impl DirectoryStream {
    fn new(dir: File) -> Result<Self> {
        // SAFETY: fdopendir consumes the descriptor only on success.
        let stream = unsafe { libc::fdopendir(dir.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let _ = dir.into_raw_fd();
        Ok(Self(stream))
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the live stream.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

impl Target {
    pub fn mode(&self) -> Result<Option<u32>> {
        let stat = match stat_at(&self.parent, &self.name) {
            Err(NotFound) => return Ok(None),
            result => result?,
        };
        match stat.st_mode & libc::S_IFMT {
            // mode_t is u16 on macOS and u32 on Linux.
            #[allow(clippy::unnecessary_cast)]
            libc::S_IFREG => Ok(Some((stat.st_mode & 0o7777) as u32)),
            libc::S_IFDIR => Err(IsDirectory),
            _ => Err(NotRegularFile),
        }
    }

    pub fn open(&self, flags: i32) -> Result<File> {
        self.mode()?;
        let file = open_at(&self.parent, &self.name, flags)?;
        if !file.metadata()?.is_file() {
            return Err(NotRegularFile);
        }
        Ok(file)
    }

    pub fn replace(
        &self,
        bytes: &[u8],
        mode: u32,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let tmp = component(format!(".gemcp-{:032x}", rand::random::<u128>()).as_bytes())?;
        let mut file = open_with_mode(
            &self.parent,
            &tmp,
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )?;
        let dir = self.parent.as_raw_fd();
        let result = (|| {
            file.write_all(bytes)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            self.mode()?;
            verify()?;
            // SAFETY: both names are single components relative to the same
            // pinned directory. renameat never dereferences the destination.
            if unsafe { libc::renameat(dir, tmp.as_ptr(), dir, self.name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        })();
        if result.is_err() {
            // SAFETY: tmp is the name created above, relative to the live parent.
            unsafe {
                libc::unlinkat(dir, tmp.as_ptr(), 0);
            }
        }
        result
    }
}
