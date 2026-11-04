//! Secret-file helpers: create-only atomic writes with owner-only permissions
//! (mode `0600` on Unix, an explicit user + `SYSTEM` DACL on Windows, see
//! `winacl`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::IdentityError;

fn io_err(path: &Path, source: std::io::Error) -> IdentityError {
    IdentityError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn random_suffix() -> Result<String, IdentityError> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|_| IdentityError::Random)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn ensure_parent(path: &Path) -> Result<PathBuf, IdentityError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.exists() {
        let mut b = fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&parent).map_err(|e| io_err(&parent, e))?;
    }
    Ok(parent)
}

#[cfg(windows)]
fn open_new_private(path: &Path) -> std::io::Result<File> {
    crate::winacl::create_new_private(path)
}

#[cfg(not(windows))]
fn open_new_private(path: &Path) -> std::io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Create `path` (which must not exist) for writing, owner-only: mode
/// `0600` on Unix, a protected user + `SYSTEM` DACL on Windows. For other
/// crates that write private files with their own atomic-rename logic; a
/// same-volume rename keeps the DACL.
pub fn create_new_private(path: &Path) -> std::io::Result<File> {
    open_new_private(path)
}

/// Write `contents` to `path` atomically, failing with
/// [`IdentityError::AlreadyExists`] if `path` exists. The file is created
/// with mode `0600` on Unix and, on Windows, with a protected DACL that
/// grants access to the current user and `SYSTEM` only. The hard link below
/// shares that security descriptor.
///
/// The data goes to a temporary file in the same directory, is fsynced, and
/// is then hard-linked into place; `link(2)` fails if the target exists, so
/// an existing key is never replaced, even by a concurrent writer.
pub(crate) fn write_new_private(path: &Path, contents: &[u8]) -> Result<(), IdentityError> {
    if path.exists() {
        return Err(IdentityError::AlreadyExists(path.to_path_buf()));
    }
    let parent = ensure_parent(path)?;
    let name = path
        .file_name()
        .ok_or(IdentityError::Format("path has no file name"))?
        .to_string_lossy()
        .into_owned();
    let tmp = parent.join(format!(".{name}.tmp-{}", random_suffix()?));
    let result = (|| {
        let mut f = open_new_private(&tmp).map_err(|e| io_err(&tmp, e))?;
        f.write_all(contents).map_err(|e| io_err(&tmp, e))?;
        f.sync_all().map_err(|e| io_err(&tmp, e))?;
        drop(f);
        match fs::hard_link(&tmp, path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(IdentityError::AlreadyExists(path.to_path_buf()))
            }
            Err(e) => Err(io_err(path, e)),
        }
    })();
    // Best effort: the temporary name is random and private.
    let _ = fs::remove_file(&tmp);
    result?;
    #[cfg(unix)]
    if let Ok(d) = File::open(&parent) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Read a small secret file, refusing files that are readable or writable by
/// group or others on Unix, files whose DACL grants access to anyone but the
/// current user, `SYSTEM` and `Administrators` on Windows, and files larger
/// than `max` bytes.
pub(crate) fn read_private(path: &Path, max: usize) -> Result<Zeroizing<Vec<u8>>, IdentityError> {
    let f = File::open(path).map_err(|e| io_err(path, e))?;
    let meta = f.metadata().map_err(|e| io_err(path, e))?;
    if !meta.is_file() {
        return Err(IdentityError::Format("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(IdentityError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
            });
        }
    }
    #[cfg(windows)]
    crate::winacl::check_private(&f, path)?;
    if meta.len() > max as u64 {
        return Err(IdentityError::Format("file too large"));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(max + 1));
    f.take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| io_err(path, e))?;
    if buf.len() > max {
        return Err(IdentityError::Format("file too large"));
    }
    Ok(buf)
}
