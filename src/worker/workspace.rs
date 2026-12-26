//! Resolve paths from a pinned workspace. Canonicalization permits reads
//! through internal links. The actual opens never follow links.
use std::{
    ffi::{CStr, CString},
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};

#[cfg(target_os = "linux")]
use libc::__errno_location as errno_ptr;
#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
use libc::__error as errno_ptr;

use super::tool::{
    Error::{self, *},
    Result,
};

pub(super) struct Workspace {
    root: PathBuf,
    dir: File,
}

pub(super) struct Target<'a> {
    workspace: &'a Workspace,
    local: PathBuf,
    parent: File,
    name: CString,
}

pub(super) struct Entry {
    pub path: String,
    pub directory: bool,
    pub size: u64,
}

const DIRECTORY_LIMIT: usize = 10_000;
const WALK_LIMIT: usize = 50_000;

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
            _ if err.raw_os_error() == Some(libc::EXDEV) => OutsideWorkspace,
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

fn open_at(parent: &File, name: &CStr, flags: i32, mode: libc::c_int) -> Result<File> {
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

// Always resolve the entire validated path from the root, including the
// filename. Starting openat2 at a previously opened parent loses confinement
// if that parent has since been moved out of the workspace.
fn open_beneath(root: &File, path: &Path, flags: i32, mode: i32) -> Result<File> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    #[cfg(target_os = "linux")]
    {
        let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| OutsideWorkspace)?;
        // SAFETY: open_how consists of integer fields, with zero required for
        // any extensions and for mode unless a file is being created.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
        if flags & libc::O_CREAT != 0 {
            how.mode = mode as u64;
        }
        how.resolve =
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
        // SAFETY: both pointers and the root descriptor live through the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of_val(&how),
            )
        };
        if fd >= 0 {
            // SAFETY: a successful openat2 transfers one new descriptor.
            return Ok(unsafe { File::from_raw_fd(fd as i32) });
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return Err(err.into());
        }
    }
    // Non-Linux and older Linux kernels can reject symlink swaps but cannot
    // prevent an already opened ancestor moving outside the root mid-walk.
    let mut dir = root.try_clone()?;
    let mut parts = path.iter().peekable();
    while let Some(part) = parts.next() {
        let name = component(part.as_bytes())?;
        if parts.peek().is_none() {
            return open_at(&dir, &name, flags, mode);
        }
        dir = open_at(&dir, &name, libc::O_DIRECTORY, 0)?;
    }
    Err(OutsideWorkspace)
}

/// Git metadata is always relative to the pinned snapshot, without links.
pub(super) fn git_directory(dir: &File) -> Result<File> {
    let git = open_beneath(dir, Path::new(".git"), libc::O_DIRECTORY, 0)?;
    if !matches!(stat_at(&git, c"commondir"), Err(NotFound)) {
        return Err(NotRegularFile);
    }
    for name in [c"objects", c"refs"] {
        if stat_at(&git, name)?.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(NotRegularFile);
        }
    }
    for name in [c"config", c"config.worktree"] {
        match stat_at(&git, name) {
            Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFREG => (),
            Err(NotFound) => (),
            _ => return Err(NotRegularFile),
        }
    }
    Ok(git)
}

pub(super) fn git_file(git: &File, path: &str) -> Result<File> {
    let path = relative(path)?;
    let path = Path::new(&path);
    let parent = open_beneath(
        git,
        path.parent().ok_or(OutsideWorkspace)?,
        libc::O_DIRECTORY,
        0,
    )?;
    let name = component(path.file_name().ok_or(NotRegularFile)?.as_bytes())?;
    if stat_at(&parent, &name)?.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(NotRegularFile);
    }
    let file = open_beneath(git, path, libc::O_RDONLY, 0)?;
    if !file.metadata()?.is_file() {
        return Err(NotRegularFile);
    }
    Ok(file)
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
        open_beneath(&self.dir, relative, libc::O_DIRECTORY, 0)
    }

    /// Keep the directory pinned through fchdir in the child. No component
    /// may redirect the command, even to a different workspace directory.
    pub fn command_dir(&self, path: &str) -> Result<File> {
        let path = relative(path)?;
        match self.directory(Path::new(&path)) {
            Err(NotRegularFile) => {
                // Preserve the command API's distinct link and non-directory errors.
                let mut dir = self.dir.try_clone()?;
                for part in Path::new(&path).iter() {
                    let name = component(part.as_bytes())?;
                    match stat_at(&dir, &name)?.st_mode & libc::S_IFMT {
                        libc::S_IFLNK => return Err(OutsideWorkspace),
                        libc::S_IFDIR => dir = open_at(&dir, &name, libc::O_DIRECTORY, 0)?,
                        _ => return Err(InvalidArguments),
                    }
                }
                Err(NotRegularFile)
            }
            result => result,
        }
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

    pub fn snapshot_dir(&self, path: &str) -> Result<File> {
        let path = relative(path)?;
        if path.split('/').any(excluded) || !self.traversal(&path)? {
            return Err(InvalidArguments);
        }
        self.directory(Path::new(&path))
    }

    pub fn target(&self, path: &str, write: bool) -> Result<Target<'_>> {
        let path = relative(path)?;
        if path == "." {
            return Err(IsDirectory);
        }
        let mut parent = self.root.clone();
        for part in Path::new(&path).parent().ok_or(OutsideWorkspace)?.iter() {
            parent.push(part);
            let meta = fs::symlink_metadata(&parent)?;
            if write && meta.is_symlink() {
                return Err(NotRegularFile);
            }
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
        let target = Target {
            workspace: self,
            local: local.to_owned(),
            parent,
            name,
        };
        if target.mode()?.is_none() && !write {
            return Err(NotFound);
        }
        Ok(target)
    }

    pub fn entries(dir: &File, path: &str) -> Result<(Vec<Entry>, bool)> {
        let mut budget = DIRECTORY_LIMIT;
        Self::read_entries(dir, path, &mut budget)
    }

    fn read_entries(dir: &File, path: &str, budget: &mut usize) -> Result<(Vec<Entry>, bool)> {
        let mut remaining = DIRECTORY_LIMIT;
        let mut entries = vec![];
        let mut truncated = false;
        let mut stream = DirectoryStream::new(dir.try_clone()?)?;
        while let Some(name) = stream.next_name()? {
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            // Count even ignored entries, before allocating or doing a stat.
            if remaining == 0 || *budget == 0 {
                truncated = true;
                break;
            }
            remaining -= 1;
            *budget -= 1;
            let Ok(s) = name.to_str() else { continue };
            let Ok(stat) = stat_at(dir, name) else {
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
                size: entry_size(stat.st_size)?,
            });
        }
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok((entries, truncated))
    }

    /// Return true if either the traversal or the visitor stopped early.
    pub fn walk(&self, path: &str, mut visit: impl FnMut(&str) -> bool) -> Result<bool> {
        if path.split('/').any(excluded) {
            return Ok(false);
        }
        // Also bound the aggregate stack for deep trees of wide directories.
        let mut remaining = WALK_LIMIT;
        let (mut stack, mut truncated) =
            Self::read_entries(&self.directory(Path::new(path))?, path, &mut remaining)?;
        stack.reverse();
        while let Some(entry) = stack.pop() {
            if entry.directory {
                let path = entry.path.trim_end_matches('/');
                if remaining == 0 || path.len() > 4096 {
                    truncated = true;
                    continue;
                }
                let dir = self.directory(Path::new(path))?;
                let (children, clipped) = Self::read_entries(&dir, path, &mut remaining)?;
                truncated |= clipped;
                stack.extend(children.into_iter().rev());
            } else if !visit(&entry.path) {
                return Ok(true);
            }
        }
        Ok(truncated)
    }
}

fn entry_size(size: libc::off_t) -> io::Result<u64> {
    u64::try_from(size).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn readdir_end(errno: libc::c_int) -> io::Result<()> {
    if errno == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(errno))
    }
}

struct DirectoryStream(*mut libc::DIR);

impl DirectoryStream {
    fn next_name(&mut self) -> io::Result<Option<&CStr>> {
        // SAFETY: errno is thread-local. The exclusive borrow keeps the stream
        // live and prevents another readdir while the name is borrowed.
        unsafe {
            let errno = errno_ptr();
            *errno = 0;
            let entry = libc::readdir(self.0);
            if entry.is_null() {
                readdir_end(*errno)?;
                return Ok(None);
            }
            Ok(Some(CStr::from_ptr((*entry).d_name.as_ptr())))
        }
    }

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

impl Target<'_> {
    fn check_parent(&self, parent: &Path) -> Result<()> {
        let current = self.workspace.directory(parent)?.metadata()?;
        let pinned = self.parent.metadata()?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(Conflict);
        }
        Ok(())
    }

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
        let file = open_beneath(&self.workspace.dir, &self.local, flags, 0o644)?;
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
        let parent = self.local.parent().ok_or(OutsideWorkspace)?;
        self.check_parent(parent)?;
        let tmp_path = parent.join(std::ffi::OsStr::from_bytes(tmp.as_bytes()));
        let mut file = open_beneath(
            &self.workspace.dir,
            &tmp_path,
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )?;
        let dir = self.parent.as_raw_fd();
        let result = (|| {
            file.write_all(bytes)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            self.mode()?;
            verify()?;
            // renameat has no RESOLVE_BENEATH equivalent. Revalidate the
            // parent, then check the named inode immediately before publishing.
            self.check_parent(parent).map_err(|_| Conflict)?;
            let opened = file.metadata()?;
            let named = stat_at(&self.parent, &tmp).map_err(|_| Conflict)?;
            // Match MetadataExt::dev() even where dev_t is signed (macOS).
            #[allow(clippy::unnecessary_cast)]
            if named.st_dev as u64 != opened.dev() || named.st_ino as u64 != opened.ino() {
                return Err(Conflict);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readdir_distinguishes_eof_from_io_failure() {
        assert!(readdir_end(0).is_ok());
        assert_eq!(
            readdir_end(libc::EIO).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
    }

    #[test]
    fn entry_size_rejects_negative_values() {
        assert_eq!(entry_size(0).unwrap(), 0);
        assert_eq!(
            entry_size(-1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn escape_and_link_errno_are_safe_errors() {
        assert_eq!(
            Error::from(io::Error::from_raw_os_error(libc::EXDEV)),
            OutsideWorkspace
        );
        assert_eq!(
            Error::from(io::Error::from_raw_os_error(libc::ELOOP)),
            NotRegularFile
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn beneath_rejects_parent_and_link_components() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        std::os::unix::fs::symlink(".", dir.path().join("link")).unwrap();
        assert_eq!(ws.directory(Path::new("..")).unwrap_err(), OutsideWorkspace);
        assert_eq!(ws.directory(Path::new("link")).unwrap_err(), NotRegularFile);
    }

    #[test]
    fn open_does_not_follow_a_moved_parent() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("root");
        fs::create_dir_all(inside.join("sub")).unwrap();
        fs::write(inside.join("sub/file"), "original").unwrap();
        let ws = Workspace::new(&inside).unwrap();
        let target = ws.target("sub/file", true).unwrap();
        fs::rename(inside.join("sub"), dir.path().join("moved")).unwrap();
        assert_eq!(target.open(libc::O_RDONLY).unwrap_err(), NotFound);
        assert_eq!(target.replace(b"new", 0o644, || Ok(())), Err(NotFound));
        assert_eq!(
            fs::read(dir.path().join("moved/file")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn substituted_temp_is_not_published() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let dest = dir.path().join("file");
        fs::write(&dest, "original").unwrap();
        let target = ws.target("file", true).unwrap();
        let result = target.replace(b"new", 0o644, || {
            let temp = dir
                .path()
                .read_dir()?
                .flatten()
                .find(|e| e.file_name().as_bytes().starts_with(b".gemcp-"))
                .ok_or(NotFound)?
                .path();
            fs::remove_file(&temp)?;
            fs::write(temp, "substitute")?;
            Ok(())
        });
        assert_eq!(result, Err(Conflict));
        assert_eq!(fs::read(dest).unwrap(), b"original");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn directory_budget_limits_collection_before_sorting() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        for name in ["c", "b", "a"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let mut budget = 2;
        let (entries, truncated) = Workspace::read_entries(&ws.dir, ".", &mut budget).unwrap();
        assert!(truncated);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].path < entries[1].path);
    }
}
