//! Filesystem operations: safe path resolution, listing, trash and uploads.

use crate::util::is_hidden_name;
#[cfg(windows)]
use crate::util::is_reserved_windows_name;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const TRASH_DIR: &str = ".Trash";
pub const PART_SUFFIX: &str = ".fernpart";
/// Temporary sibling used while replacing a file's contents.
pub const EDIT_SUFFIX: &str = ".fernedit";

#[derive(Debug)]
pub enum FsError {
    BadPath,
    NotFound,
    Forbidden,
    /// The volume cannot take the bytes. Reported separately from `Io` because
    /// it is a capacity problem the user can act on, not a server fault.
    NoSpace,
    /// The path is the root of a mounted volume. It cannot be removed, renamed
    /// or replaced: the kernel refuses to move a mount point, and deleting the
    /// tree would destroy the volume's contents.
    MountPoint,
    /// The two ends of a move sit on different filesystems, so `rename` cannot
    /// carry the entry across. The caller may copy instead; the user has to be
    /// told why the cheap move was refused.
    CrossDevice,
    /// The entry is held open or mounted, so the filesystem refuses to move or
    /// remove it right now. Transient, so it is worth retrying.
    Busy,
    Io(io::Error),
}

/// `ENOSPC` and its quota relatives. `io::ErrorKind::StorageFull` is not stable
/// on the supported toolchain, so the raw platform codes are compared instead.
#[cfg(windows)]
fn is_no_space(e: &io::Error) -> bool {
    // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL
    matches!(e.raw_os_error(), Some(39) | Some(112))
}

#[cfg(target_os = "linux")]
fn is_no_space(e: &io::Error) -> bool {
    // ENOSPC, EDQUOT
    matches!(e.raw_os_error(), Some(28) | Some(122))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_no_space(e: &io::Error) -> bool {
    // ENOSPC, EDQUOT
    matches!(e.raw_os_error(), Some(28) | Some(69))
}

#[cfg(not(any(windows, unix)))]
fn is_no_space(_e: &io::Error) -> bool {
    false
}

/// `EXDEV` / `ERROR_NOT_SAME_DEVICE`: `rename` cannot cross a mount boundary.
/// Shared with the recycle bin, which falls back to copy and delete on it.
#[cfg(windows)]
pub fn is_cross_device(e: &io::Error) -> bool {
    e.raw_os_error() == Some(17)
}

#[cfg(unix)]
pub fn is_cross_device(e: &io::Error) -> bool {
    e.raw_os_error() == Some(18)
}

#[cfg(not(any(windows, unix)))]
pub fn is_cross_device(_e: &io::Error) -> bool {
    false
}

/// `EBUSY` and the Windows sharing violations: the entry is in use elsewhere.
#[cfg(windows)]
fn is_busy(e: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_BUSY
    matches!(e.raw_os_error(), Some(32) | Some(33) | Some(170))
}

#[cfg(unix)]
fn is_busy(e: &io::Error) -> bool {
    e.raw_os_error() == Some(16)
}

#[cfg(not(any(windows, unix)))]
fn is_busy(_e: &io::Error) -> bool {
    false
}

impl From<io::Error> for FsError {
    fn from(e: io::Error) -> Self {
        if is_no_space(&e) {
            return FsError::NoSpace;
        }
        // Both describe a situation the user can act on, so they keep a code
        // of their own instead of arriving as an opaque `io_error` whose text
        // is the raw libc message ("Cross-device link (os error 18)").
        if is_cross_device(&e) {
            return FsError::CrossDevice;
        }
        if is_busy(&e) {
            return FsError::Busy;
        }
        match e.kind() {
            io::ErrorKind::NotFound => FsError::NotFound,
            io::ErrorKind::PermissionDenied => FsError::Forbidden,
            _ => FsError::Io(e),
        }
    }
}

impl FsError {
    pub fn status(&self) -> u16 {
        match self {
            FsError::BadPath => 400,
            FsError::NotFound => 404,
            FsError::Forbidden => 403,
            FsError::NoSpace => 507,
            FsError::MountPoint => 409,
            FsError::CrossDevice => 409,
            FsError::Busy => 409,
            FsError::Io(_) => 500,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            FsError::BadPath => "bad_path",
            FsError::NotFound => "not_found",
            FsError::Forbidden => "forbidden",
            FsError::NoSpace => "no_space",
            FsError::MountPoint => "mount_point",
            FsError::CrossDevice => "cross_device",
            FsError::Busy => "busy",
            FsError::Io(_) => "io_error",
        }
    }

    pub fn message(&self) -> String {
        match self {
            FsError::BadPath => "invalid path".into(),
            FsError::NotFound => "not found".into(),
            FsError::Forbidden => "permission denied".into(),
            FsError::NoSpace => "not enough space on the volume".into(),
            FsError::MountPoint => {
                "a mount point is involved; unmount it on the server first".into()
            }
            FsError::CrossDevice => "source and destination are on different filesystems".into(),
            FsError::Busy => "the entry is in use by another program".into(),
            FsError::Io(e) => e.to_string(),
        }
    }
}

/// Joins a decoded URL path onto the shared root, rejecting traversal.
pub fn resolve(root: &Path, rel: &str) -> Result<PathBuf, FsError> {
    let mut out = root.to_path_buf();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\0') {
            return Err(FsError::BadPath);
        }
        #[cfg(windows)]
        {
            if is_reserved_windows_name(seg) || seg.ends_with('.') || seg.ends_with(' ') {
                return Err(FsError::BadPath);
            }
            if seg.contains(':') {
                return Err(FsError::BadPath);
            }
        }
        out.push(seg);
    }
    Ok(out)
}

/// Rejects paths that escape the root through symlinks or junctions.
pub fn ensure_inside(root: &Path, path: &Path) -> Result<(), FsError> {
    let root_real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    // Validate through the nearest existing ancestor so a file uploaded into a
    // folder that does not exist yet (a folder upload) is still checked.
    let mut probe = path.to_path_buf();
    loop {
        match fs::canonicalize(&probe) {
            Ok(real) => {
                return if real.starts_with(&root_real) {
                    Ok(())
                } else {
                    Err(FsError::Forbidden)
                };
            }
            Err(_) => match probe.parent() {
                Some(p) if !p.as_os_str().is_empty() => probe = p.to_path_buf(),
                _ => return Err(FsError::NotFound),
            },
        }
    }
}

/// Normalized, root relative path used in API responses (`/` for the root).
pub fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut s = String::from("/");
    let mut first = true;
    for comp in rel.components() {
        if !first {
            s.push('/');
        }
        first = false;
        s.push_str(&comp.as_os_str().to_string_lossy());
    }
    s
}

#[derive(Debug, Clone)]
pub struct EntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub mode: u32,
    pub hidden: bool,
    pub is_link: bool,
}

pub fn list_dir(root: &Path, path: &Path, show_hidden: bool) -> Result<Vec<EntryInfo>, FsError> {
    ensure_inside(root, path)?;
    let mut out = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == TRASH_DIR {
            continue;
        }
        let hidden = is_hidden_name(&name) || is_internal_name(&name);
        if hidden && !show_hidden {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let file_type = meta.file_type();
        let is_link = file_type.is_symlink();
        let mut meta = meta;
        if is_link {
            if let Ok(target_meta) = fs::metadata(entry.path()) {
                meta = target_meta;
            }
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push(EntryInfo {
            name,
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime,
            mode: mode_of(&meta),
            hidden,
            is_link,
        });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(_meta: &fs::Metadata) -> u32 {
    0
}

pub fn create_dir(root: &Path, path: &Path) -> Result<(), FsError> {
    ensure_inside(root, path)?;
    if path.exists() {
        return Err(FsError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists",
        )));
    }
    fs::create_dir(path)?;
    Ok(())
}

/// Creates an empty file, refusing to overwrite anything already there.
pub fn create_file(root: &Path, path: &Path) -> Result<(), FsError> {
    ensure_inside(root, path)?;
    if path.exists() {
        return Err(FsError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists",
        )));
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    Ok(())
}

pub fn rename(root: &Path, from: &Path, to: &Path) -> Result<(), FsError> {
    ensure_inside(root, from)?;
    ensure_inside(root, to)?;
    if !from.exists() {
        return Err(FsError::NotFound);
    }
    // Moving a mount point would unmount the volume; the kernel refuses it,
    // but reporting the reason as "resource busy" helps nobody.
    if crate::mounts::is_mount_point(from) {
        return Err(FsError::MountPoint);
    }
    if to.exists() {
        return Err(FsError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "target already exists",
        )));
    }
    if let Some(parent) = to.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::rename(from, to)?;
    Ok(())
}

pub fn remove_entry(path: &Path) -> Result<(), FsError> {
    // `remove_dir_all` on a mount point would empty the mounted volume before
    // failing to remove the mount point itself, and a tree that contains a
    // mounted volume has the same problem one level down.
    if crate::mounts::is_mount_point(path) || crate::mounts::contains_mount_point(path) {
        return Err(FsError::MountPoint);
    }
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Recursively copies `from` to `to`, which must not exist yet. Symbolic links
/// are skipped so a copy can neither escape the shared root nor loop forever.
pub fn copy_entry(root: &Path, from: &Path, to: &Path) -> Result<(), FsError> {
    ensure_inside(root, from)?;
    ensure_inside(root, to)?;
    let meta = match fs::symlink_metadata(from) {
        Ok(m) => m,
        Err(ref e) if e.kind() == io::ErrorKind::NotFound => return Err(FsError::NotFound),
        Err(e) => return Err(e.into()),
    };
    if to.exists() {
        return Err(FsError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "target already exists",
        )));
    }
    if meta.is_dir() && to.starts_with(from) {
        return Err(FsError::BadPath);
    }
    if let Some(parent) = to.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    copy_tree(from, to, &meta)
}

fn copy_tree(from: &Path, to: &Path, meta: &fs::Metadata) -> Result<(), FsError> {
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let child = fs::symlink_metadata(entry.path())?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), &child)?;
        }
        let _ = fs::set_permissions(to, meta.permissions());
        Ok(())
    } else {
        fs::copy(from, to)?;
        Ok(())
    }
}

pub struct UploadWriter {
    file: File,
    pub written: u64,
}

impl UploadWriter {
    /// Opens `<target>.fernpart`, seeking to `offset`. Bytes already kept from
    /// an earlier attempt survive unless `restart` explicitly discards them.
    pub fn open(final_path: &Path, offset: u64, restart: bool) -> Result<UploadWriter, FsError> {
        let temp = temp_path(final_path);
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&temp)?;
        if restart {
            file.set_len(0)?;
        } else if file.metadata().map(|m| m.len()).unwrap_or(0) < offset {
            return Err(FsError::BadPath);
        }
        file.seek(SeekFrom::Start(offset))?;
        Ok(UploadWriter { file, written: 0 })
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), FsError> {
        self.file.write_all(data)?;
        self.written += data.len() as u64;
        Ok(())
    }

    pub fn finish(self, final_path: &Path) -> Result<(), FsError> {
        let UploadWriter { file, .. } = self;
        file.sync_all()?;
        drop(file);
        let temp = temp_path(final_path);
        if final_path.exists() {
            remove_entry(final_path)?;
        }
        fs::rename(&temp, final_path)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn abort(self, final_path: &Path) {
        let temp = temp_path(final_path);
        drop(self.file);
        let _ = fs::remove_file(temp);
    }
}

/// Drops the leftover `<target>.fernpart` of an abandoned upload.
pub fn discard_partial(final_path: &Path) -> Result<(), FsError> {
    match fs::remove_file(temp_path(final_path)) {
        Ok(()) => Ok(()),
        Err(ref e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Names the server manages itself; they are hidden from listings.
pub fn is_internal_name(name: &str) -> bool {
    name.ends_with(PART_SUFFIX) || name.ends_with(EDIT_SUFFIX)
}

/// Replaces a file's contents through a temporary sibling, keeping the
/// original permission bits (a rename would otherwise reset them on Unix).
pub fn replace_contents(path: &Path, data: &[u8]) -> Result<(), FsError> {
    let temp = edit_temp_path(path);
    let original_mode = fs::metadata(path).ok().map(|m| m.permissions());
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    if let Some(perm) = original_mode {
        let _ = fs::set_permissions(&temp, perm);
    }
    if path.exists() {
        if let Err(e) = fs::remove_file(path) {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
    }
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    Ok(())
}

fn edit_temp_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(EDIT_SUFFIX);
    final_path.with_file_name(name)
}

pub fn temp_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(PART_SUFFIX);
    final_path.with_file_name(name)
}

pub fn existing_partial(final_path: &Path) -> u64 {
    fs::metadata(temp_path(final_path))
        .map(|m| m.len())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::now_secs;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fern-test-{}-{}-{}",
            tag,
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejects_traversal() {
        let root = PathBuf::from("/srv/web");
        assert!(resolve(&root, "/a/b").is_ok());
        assert!(matches!(resolve(&root, "/../etc"), Err(FsError::BadPath)));
        assert!(matches!(resolve(&root, "/a/../../b"), Err(FsError::BadPath)));
        assert!(resolve(&root, "/a\0b").is_err());
    }

    #[test]
    fn lists_and_hides() {
        let root = temp_root("list");
        fs::write(root.join("a.txt"), b"hello").unwrap();
        fs::write(root.join(".hidden"), b"x").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        let visible = list_dir(&root, &root, false).unwrap();
        assert_eq!(visible.len(), 2);
        assert!(visible[0].is_dir);
        let all = list_dir(&root, &root, true).unwrap();
        assert_eq!(all.len(), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upload_resumes_from_offset() {
        let root = temp_root("upload");
        let target = root.join("big.bin");
        let mut w = UploadWriter::open(&target, 0, false).unwrap();
        w.write_chunk(b"hello ").unwrap();
        drop(w);
        let mut w = UploadWriter::open(&target, 6, false).unwrap();
        w.write_chunk(b"world").unwrap();
        w.finish(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello world");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reopening_at_zero_keeps_data_unless_restarting() {
        let root = temp_root("upload-keep");
        let target = root.join("keep.bin");
        let mut w = UploadWriter::open(&target, 0, false).unwrap();
        w.write_chunk(b"keep me").unwrap();
        drop(w);

        // A plain reopen at zero must not truncate: the caller validates the
        // offset against `existing_partial` and only restarts on request.
        let mut w = UploadWriter::open(&target, 0, false).unwrap();
        w.write_chunk(b"K").unwrap();
        drop(w);
        assert_eq!(existing_partial(&target), 7);

        let mut w = UploadWriter::open(&target, 0, true).unwrap();
        w.write_chunk(b"fresh").unwrap();
        w.finish(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"fresh");
        assert!(is_internal_name("a.fernpart"));
        assert!(!is_internal_name("a.txt"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_points_are_reported_as_a_conflict() {
        let err = FsError::MountPoint;
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "mount_point");
        assert!(err.message().contains("mount point"));
    }

    #[test]
    fn cross_device_and_busy_keep_their_own_codes() {
        #[cfg(windows)]
        let codes = (17, 32);
        #[cfg(unix)]
        let codes = (18, 16);
        #[cfg(not(any(windows, unix)))]
        let codes = (0, 0);
        if codes.0 == 0 {
            return;
        }

        let xdev: FsError = io::Error::from_raw_os_error(codes.0).into();
        assert!(matches!(xdev, FsError::CrossDevice));
        assert_eq!(xdev.status(), 409);
        assert_eq!(xdev.code(), "cross_device");
        assert!(xdev.message().contains("different filesystems"));

        let busy: FsError = io::Error::from_raw_os_error(codes.1).into();
        assert!(matches!(busy, FsError::Busy));
        assert_eq!(busy.status(), 409);
        assert_eq!(busy.code(), "busy");
        assert!(busy.message().contains("in use"));
    }

    #[test]
    fn disk_full_is_reported_as_insufficient_storage() {
        // ENOSPC differs per platform, so the codes are read from the same
        // constants the helper uses.
        #[cfg(windows)]
        let code = 112;
        #[cfg(unix)]
        let code = 28;
        #[cfg(not(any(windows, unix)))]
        let code = 0;

        let err: FsError = io::Error::from_raw_os_error(code).into();
        if code == 0 {
            assert!(matches!(err, FsError::Io(_)));
            return;
        }
        assert!(matches!(err, FsError::NoSpace));
        assert_eq!(err.status(), 507);
        assert_eq!(err.code(), "no_space");
        // Anything else keeps the generic mapping.
        let other: FsError = io::Error::from(io::ErrorKind::PermissionDenied).into();
        assert!(matches!(other, FsError::Forbidden));
    }
}
