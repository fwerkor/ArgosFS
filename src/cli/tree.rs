use super::*;

fn c_path(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

const XATTR_READ_RETRIES: usize = 4;

pub(super) fn read_xattrs(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let c_path = c_path(path)?;
    let mut names = Vec::new();
    for _ in 0..XATTR_READ_RETRIES {
        let size = unsafe { libc::llistxattr(c_path.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP)) {
                return Ok(Vec::new());
            }
            return Err(err.into());
        }
        if size == 0 {
            names.clear();
            break;
        }
        names.resize(size as usize, 0);
        let read = unsafe {
            libc::llistxattr(
                c_path.as_ptr(),
                names.as_mut_ptr().cast::<libc::c_char>(),
                names.len(),
            )
        };
        if read >= 0 {
            names.truncate(read as usize);
            break;
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ERANGE)) {
            return Err(err.into());
        }
    }
    let mut out = Vec::new();
    for raw_name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::str::from_utf8(raw_name)
            .with_context(|| format!("non-UTF-8 xattr name on {}", path.display()))?;
        let value = read_xattr(path, name)
            .with_context(|| format!("read xattr {name:?} from {}", path.display()))?;
        out.push((name.to_string(), value));
    }
    Ok(out)
}

fn read_xattr(path: &Path, name: &str) -> Result<Vec<u8>> {
    let c_path = c_path(path)?;
    let c_name = CString::new(name)?;
    let mut value = Vec::new();
    for attempt in 0..XATTR_READ_RETRIES {
        let size =
            unsafe { libc::lgetxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(io::Error::last_os_error().into());
        }
        value.resize(size as usize, 0);
        let read = unsafe {
            libc::lgetxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                value.as_mut_ptr().cast::<libc::c_void>(),
                value.len(),
            )
        };
        if read >= 0 {
            value.truncate(read as usize);
            return Ok(value);
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ERANGE)) || attempt + 1 == XATTR_READ_RETRIES {
            return Err(err.into());
        }
    }
    Ok(value)
}

/// Namespaces a host filesystem may refuse. The exported tree is a portable
/// copy, so an ACL the destination cannot represent is reported to stderr and
/// skipped rather than aborting the whole export half-written.
fn export_only_xattr(name: &str) -> bool {
    name.starts_with("security.")
        || name.starts_with("system.nfs4_acl")
        || name.starts_with("system.posix_acl")
        || name.starts_with("trusted.")
        || name == crate::acl::NFS4_ACL_XATTR
}

pub(super) fn write_xattr_nofollow(path: &Path, name: &str, value: &[u8]) -> Result<()> {
    let c_path = c_path(path)?;
    let c_name = CString::new(name)?;
    let rc = unsafe {
        libc::lsetxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            value.as_ptr().cast::<libc::c_void>(),
            value.len(),
            0,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if export_only_xattr(name) && matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP)) {
            eprintln!(
                "export: {} cannot represent {name}; skipped",
                path.display()
            );
            return Ok(());
        }
        return Err(err.into());
    }
    Ok(())
}

pub(super) fn lchown_path(path: &Path, uid: u32, gid: u32) -> Result<()> {
    let c_path = c_path(path)?;
    let rc = unsafe { libc::lchown(c_path.as_ptr(), uid, gid) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        // An unprivileged export cannot hand ownership to another uid, and a
        // host filesystem may refuse it outright. Report and continue: the
        // caller is producing a portable copy, not restoring a filesystem.
        if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP)) {
            eprintln!(
                "export: cannot set owner {uid}:{gid} on {}; kept current owner",
                path.display()
            );
            return Ok(());
        }
        return Err(err).with_context(|| format!("lchown {}", path.display()));
    }
    Ok(())
}
