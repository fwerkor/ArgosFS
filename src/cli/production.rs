//! Production block-pool operations using the certified namespace directly.
use super::*;
use crate::storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind};
use fuser::{Config, MountOption, SessionACL};

pub(super) fn open(storage: commands::ResolvedBackendArgs, degraded: bool) -> Result<ManagedPool> {
    // A host selector names the volume root; its members are derived, so a
    // selector file works the same way a loop images list does.
    let (backend, paths) = match storage.backend {
        BackendKind::LoopBlock => (BackendKind::LoopBlock, storage.images),
        BackendKind::RawBlock => (BackendKind::RawBlock, storage.devices),
        BackendKind::Host => {
            let root = storage
                .images
                .first()
                .or_else(|| storage.devices.first())
                .context("host selector requires the volume root")?;
            let paths = host_pool_members(root)?
                .with_context(|| format!("{} is not a segmented host volume", root.display()))?;
            (BackendKind::Host, paths)
        }
    };
    let mut pool = ManagedPool::open(backend, &paths, degraded)?;
    if let Some(requested) = storage.pool {
        if pool.pool_uuid.to_string() != requested && pool.label() != requested {
            bail!("pool identity mismatch: expected {requested}");
        }
    }
    let mut explicitly_unlocked = BTreeSet::new();
    for (epoch, path) in storage.key_files {
        let pass = zeroize::Zeroizing::new(
            fs::read_to_string(&path)
                .with_context(|| format!("read key file {}", path.display()))?,
        );
        pool.fs
            .unlock_epoch(epoch, pass.trim_end_matches(['\r', '\n']))?;
        explicitly_unlocked.insert(epoch);
    }
    // Rely on the environment only for epochs an explicit selector did not
    // already unlock, so the selector always wins.
    if pool
        .fs
        .locked_key_epochs()?
        .iter()
        .any(|epoch| !explicitly_unlocked.contains(epoch))
    {
        unlock_from_environment(&mut pool)?;
    }
    Ok(pool)
}

pub(super) fn report(
    pool: &ManagedPool,
    backend: BackendKind,
    mode: RootMountMode,
) -> rootfs::RootPreflightReport {
    let total = pool.layout.devices.len();
    let available = pool.available.len();
    let degraded = available < total;
    let readonly = !matches!(
        mode,
        RootMountMode::ReadWrite | RootMountMode::DegradedReadWrite
    );
    let keys = pool.fs.locked_key_epochs();
    let keys_ready = keys.as_ref().is_ok_and(Vec::is_empty);
    let can_mount_readonly = available >= pool.layout.data_shards && keys_ready;
    // A degraded writable root must have an explicitly selected viable
    // encoding layout; the normal root entry point never drops parity silently.
    let can_mount_readwrite =
        !degraded && keys_ready && pool.fs.view_writable("live").unwrap_or(false);
    let mut errors = Vec::new();
    match keys {
        Ok(locked) if !locked.is_empty() => {
            errors.push(format!("missing payload keys for epochs {locked:?}"))
        }
        Err(e) => errors.push(format!("cannot validate payload key registry: {e}")),
        _ => {}
    }
    if !can_mount_readonly || (!readonly && !can_mount_readwrite) {
        errors.push(
            "requested root mode lacks a complete writable layout or sufficient members".into(),
        );
    }
    if degraded && matches!(mode, RootMountMode::ReadOnly) {
        errors.push("degraded root requires an explicit degraded or recovery mode".into());
    }
    rootfs::RootPreflightReport {
        ok: errors.is_empty(),
        backend,
        mode: mode.as_str().into(),
        total_devices: total,
        available_devices: available,
        missing_devices: total - available,
        redundancy: pool.layout.parity_shards,
        degraded,
        readonly,
        can_mount_readonly,
        can_mount_readwrite,
        recommended_mode: if can_mount_readwrite {
            "rw"
        } else {
            "degraded-ro"
        }
        .into(),
        replayed: false,
        invalid_journal_entries: 0,
        issues: vec![],
        errors,
    }
}

pub(super) fn mount_root(
    pool: ManagedPool,
    mode: RootMountMode,
    target: &Path,
    options: &[String],
    control_socket: Option<&Path>,
    metrics: Option<&str>,
) -> Result<()> {
    let readonly = !matches!(
        mode,
        RootMountMode::ReadWrite | RootMountMode::DegradedReadWrite
    );
    if unsafe { libc::geteuid() } != 0
        && options
            .iter()
            .any(|s| s.split(',').any(|v| matches!(v, "dev" | "suid")))
    {
        bail!("privileged root mount options require root");
    }
    let mut config = Config::default();
    // FUSE request readers dispatch stateful work to execution queues.
    config.n_threads = Some(
        std::env::var("ARGOSFS_FUSE_REQUEST_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|n| n.clamp(1, 64))
            .unwrap_or(8),
    );
    // The filesystem performs all authorization itself: POSIX DAC for inodes
    // without an NFSv4 ACL, and the ordered ACL alone for inodes that have one.
    // Kernel `default_permissions` would apply POSIX DAC first and make every
    // ACL grant unreachable, so it must never be enabled here.
    config.mount_options = vec![MountOption::FSName("argosfs".into())];
    if readonly {
        config.mount_options.push(MountOption::RO);
    }

    use crate::frontend::managed_writable::CacheMode;
    let mut cache_mode = CacheMode::Auto;
    let kernel_posix_acl = !options
        .iter()
        .flat_map(|s| s.split(','))
        .any(|v| v == "nfs4_acl");
    for option in options.iter().flat_map(|s| s.split(',')) {
        match option {
            "" => {}
            "nfs4_acl" => {}
            "default_permissions" => {
                if !kernel_posix_acl {
                    bail!("nfs4_acl conflicts with default_permissions");
                }
                // Kernel DAC would run ahead of this filesystem's own
                // authorization and defeat every ACL grant, so the option
                // cannot take effect. Refusing the mount would break existing
                // automation for a request that is a no-op here.
                eprintln!(
                    "note: default_permissions is ignored; this filesystem enforces POSIX DAC and NFSv4 ACLs itself"
                )
            }
            "direct_io" => {
                if cache_mode == CacheMode::Writeback {
                    bail!("direct_io conflicts with kernel_writeback");
                }
                cache_mode = CacheMode::Direct;
            }
            "no_kernel_writeback" => {
                if cache_mode == CacheMode::Writeback {
                    bail!("conflicting writeback options");
                }
                if cache_mode != CacheMode::Direct {
                    cache_mode = CacheMode::Buffered;
                }
            }
            "kernel_writeback" => {
                if readonly
                    || !kernel_posix_acl
                    || !matches!(cache_mode, CacheMode::Auto | CacheMode::Writeback)
                {
                    bail!("kernel_writeback requires writable buffered I/O");
                }
                cache_mode = CacheMode::Writeback;
            }
            "allow_other" => config.acl = SessionACL::All,
            "allow_root" if config.acl != SessionACL::All => config.acl = SessionACL::RootAndOwner,
            "allow_root" => {}
            "rw" if !readonly => {}
            "ro" if readonly => {}
            "dev" => config.mount_options.push(MountOption::Dev),
            "nodev" => config.mount_options.push(MountOption::NoDev),
            "suid" => config.mount_options.push(MountOption::Suid),
            "nosuid" => config.mount_options.push(MountOption::NoSuid),
            "exec" => config.mount_options.push(MountOption::Exec),
            "noexec" => config.mount_options.push(MountOption::NoExec),
            "noatime" => config.mount_options.push(MountOption::NoAtime),
            "atime" => config.mount_options.push(MountOption::Atime),
            "sync" => config.mount_options.push(MountOption::Sync),
            "async" => config.mount_options.push(MountOption::Async),
            "dirsync" => config.mount_options.push(MountOption::DirSync),
            _ => bail!("unsupported or conflicting root mount option: {option}"),
        }
    }
    if cache_mode == CacheMode::Auto {
        cache_mode = if !readonly
            && options
                .iter()
                .flat_map(|s| s.split(','))
                .any(|v| v == "default_permissions")
        {
            CacheMode::Writeback
        } else {
            CacheMode::Buffered
        };
    }
    if readonly {
        crate::frontend::managed_readonly::mount_with_monitor(
            pool.fs,
            "live".into(),
            target,
            config,
            control_socket,
            metrics,
            kernel_posix_acl,
        )?;
    } else {
        let layout = pool.layout.clone();
        crate::frontend::managed_writable::mount_pool_with_config(
            pool,
            "live".into(),
            layout,
            target,
            control_socket,
            config,
            crate::frontend::managed_writable::MountServices {
                monitor_only: true,
                metrics,
                cache_mode,
                kernel_posix_acl,
            },
        )?;
    }
    Ok(())
}

pub(super) fn mkfs(
    storage: commands::ResolvedBackendArgs,
    k: usize,
    m: usize,
    image_size: Option<u64>,
    label: &str,
    compression: Compression,
    compression_level: i32,
) -> Result<()> {
    let kind = storage.backend;
    if !storage.key_files.is_empty() {
        bail!("existing key epochs cannot be supplied to mkfs; use enable-encryption after formatting");
    }
    let paths = match kind {
        BackendKind::LoopBlock => storage.images,
        BackendKind::RawBlock => storage.devices,
        BackendKind::Host => bail!("not a block backend"),
    };
    if !(-7..=22).contains(&compression_level) {
        bail!("compression level out of range");
    }
    if k == 0 || k.checked_add(m) != Some(paths.len()) || paths.len() > 32 {
        bail!("layout must use every supplied member (1..32)");
    }
    if kind == BackendKind::LoopBlock {
        let size = block_image_size(kind, image_size)?;
        for path in &paths {
            if !path.exists() {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)?;
                file.set_len(size)?;
            }
        }
    } else if image_size.is_some() {
        bail!("--image-size is only valid for loop images");
    }
    let mut pool = ManagedPool::format(kind, &paths, u32::try_from(k)?, u32::try_from(m)?, label)?;
    pool.fs
        .set_compression_policy(compression, compression_level)?;
    pool.fs.sync()?;
    println!(
        "{}",
        json!({"pool_uuid":pool.pool_uuid,"pool_name":pool.label(),"format":"segmented","capacity":pool.fs.capacity_usage()?})
    );
    Ok(())
}

/// Format a host-directory volume. The volume stays a single movable tree:
/// all member images live under `<root>/.argosfs/host/` and the metadata is
/// the same segmented format a loop or raw pool uses.
#[allow(clippy::too_many_arguments)] // format policy mirrors `managed mkfs`
pub(super) fn mkfs_host(
    root: &Path,
    count: usize,
    k: u32,
    m: u32,
    member_bytes: Option<u64>,
    compression: Compression,
    compression_level: i32,
    force: bool,
) -> Result<()> {
    if !(-7..=22).contains(&compression_level) {
        bail!("compression level out of range");
    }
    if k == 0 || k.checked_add(m) != Some(count as u32) {
        bail!("layout must use every member");
    }
    if force {
        eprintln!("--force does not erase existing pools; use an empty root");
    }
    // Never overwrite a populated volume, and never mix a host volume with
    // the retired directory-based metadata.
    if root.join(".argosfs/metadata.json").exists() || root.join(".argosfs/devices").exists() {
        bail!(
            "{} already holds the retired host-format metadata; use a fresh root",
            root.display()
        );
    }
    let bytes = member_bytes.unwrap_or(8 * 1024 * 1024 * 1024);
    let paths = crate::storage::raw::managed_pool::host_member_paths(root, count, bytes)?;
    let mut pool = ManagedPool::format(BackendKind::Host, &paths, k, m, "host")?;
    pool.fs
        .set_compression_policy(compression, compression_level)?;
    pool.fs.sync()?;
    println!(
        "{}",
        json!({
            "pool_uuid": pool.pool_uuid,
            "pool_name": pool.label(),
            "format": "segmented",
            "backend": "host",
            "members": paths,
            "capacity": pool.fs.capacity_usage()?
        })
    );
    Ok(())
}

pub(super) fn import_tree(pool: &mut ManagedPool, source: &Path, dest: &str) -> Result<()> {
    if !source.is_dir() {
        bail!("source must be a directory");
    }
    // Validate the whole destination before creating anything, so a rejected
    // path cannot leave behind the intermediate directories it named.
    let parts = dest
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>();
    if parts.contains(&"..") {
        bail!("invalid destination path");
    }
    let mut base = 1;
    for part in parts {
        base = match pool.fs.lookup("live", base, part.as_bytes())? {
            Some(id) => id,
            None => pool.fs.create(
                "live",
                base,
                part.as_bytes(),
                NamespaceKind::Directory,
                0o755,
                0,
                0,
            )?,
        };
        if pool.fs.stat("live", base)?.kind != NamespaceKind::Directory {
            bail!("destination is not a directory");
        }
    }
    let mut dirs = BTreeMap::from([(PathBuf::new(), base)]);
    let mut files = BTreeMap::<(u64, u64), u64>::new();
    let mut attributes = vec![(source.to_path_buf(), base)];
    for entry in walkdir::WalkDir::new(source)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry?;
        pool.ensure_metadata_headroom(512)?;
        let path = entry.path();
        if path == source {
            continue;
        }
        let rel = path.strip_prefix(source)?;
        let parent = *dirs
            .get(rel.parent().unwrap_or_else(|| Path::new("")))
            .context("missing import parent")?;
        let name = rel.file_name().context("missing import name")?.as_bytes();
        let meta = fs::symlink_metadata(path)?;
        let ft = meta.file_type();
        let mode = meta.mode();
        let existing = pool.fs.lookup("live", parent, name)?;
        let id = if ft.is_dir() {
            let id = match existing {
                Some(id) if pool.fs.stat("live", id)?.kind == NamespaceKind::Directory => id,
                Some(_) => bail!("import directory conflicts with an existing inode"),
                None => pool.fs.create(
                    "live",
                    parent,
                    name,
                    NamespaceKind::Directory,
                    mode,
                    meta.uid(),
                    meta.gid(),
                )?,
            };
            dirs.insert(rel.to_path_buf(), id);
            attributes.push((path.to_path_buf(), id));
            continue;
        } else if ft.is_file() {
            let key = (meta.dev(), meta.ino());
            if let Some(&id) = files.get(&key) {
                if existing != Some(id) {
                    if existing.is_some() {
                        bail!("import hardlink conflicts with existing inode");
                    }
                    pool.fs.link("live", id, parent, name)?;
                }
                continue;
            }
            let id = match existing {
                Some(id) if pool.fs.stat("live", id)?.kind == NamespaceKind::File => {
                    pool.fs.truncate("live", id, 0, &pool.layout)?;
                    id
                }
                Some(_) => bail!("import regular file conflicts with existing inode"),
                None => pool.fs.create(
                    "live",
                    parent,
                    name,
                    NamespaceKind::File,
                    mode,
                    meta.uid(),
                    meta.gid(),
                )?,
            };
            let mut file = fs::File::open(path)?;
            let mut buf = vec![0; 64 * 1024];
            let mut offset = 0;
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                pool.ensure_metadata_headroom(512)?;
                if buf[..n].iter().any(|&b| b != 0) {
                    pool.fs
                        .write_at("live", id, offset, &buf[..n], &pool.layout)?;
                }
                offset += n as u64;
            }
            pool.fs.truncate("live", id, offset, &pool.layout)?;
            if meta.nlink() > 1 {
                files.insert(key, id);
            }
            id
        } else if ft.is_symlink() {
            if existing.is_some() {
                bail!("import symlink conflicts with existing inode");
            }
            pool.fs.symlink(
                "live",
                parent,
                name,
                fs::read_link(path)?.as_os_str().as_bytes(),
                meta.uid(),
                meta.gid(),
            )?
        } else if ft.is_char_device() || ft.is_block_device() || ft.is_fifo() || ft.is_socket() {
            if existing.is_some() {
                bail!("import special file conflicts with existing inode");
            }
            pool.fs.mknod(
                "live",
                parent,
                name,
                mode,
                0,
                u32::try_from(meta.rdev())?,
                meta.uid(),
                meta.gid(),
            )?
        } else {
            bail!("unsupported source inode type");
        };
        import_attributes(pool, path, id)?;
        pool.fs.maintenance_step()?;
    }
    for (path, id) in attributes.into_iter().rev() {
        pool.ensure_metadata_headroom(512)?;
        import_attributes(pool, &path, id)?;
        pool.fs.maintenance_step()?;
    }
    pool.fs.sync()?;
    Ok(())
}

fn import_attributes(pool: &mut ManagedPool, path: &Path, id: u64) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let ns = |sec: i64, nano: i64| -> Result<u64> {
        u64::try_from(sec)?
            .checked_mul(1_000_000_000)
            .and_then(|n| n.checked_add(u64::try_from(nano).ok()?))
            .context("timestamp out of range")
    };
    pool.fs.set_attributes(
        "live",
        id,
        None,
        Some((meta.uid(), meta.gid())),
        Some((
            ns(meta.atime(), meta.atime_nsec())?,
            ns(meta.mtime(), meta.mtime_nsec())?,
        )),
    )?;
    if !meta.file_type().is_symlink() {
        pool.fs
            .set_attributes("live", id, Some(meta.mode()), None, None)?;
    }
    for (name, value) in tree::read_xattrs(path)? {
        pool.fs
            .setxattr("live", id, &name, &value)
            .with_context(|| format!("import xattr {name} from {}", path.display()))?;
    }
    Ok(())
}

/// Export only to an empty directory. Never traverse a pre-existing
/// destination symlink or replace unrelated files.
pub(super) fn export_tree(pool: &ManagedPool, dest: &Path) -> Result<()> {
    if !dest.exists() {
        // The destination's parent may not exist yet; an operator naming
        // `exports/run-1` should not have to create `exports` first.
        fs::create_dir_all(dest)?;
    }
    if !fs::symlink_metadata(dest)?.is_dir() || fs::read_dir(dest)?.next().is_some() {
        bail!("export destination must be a real empty directory");
    }
    let mut files = BTreeMap::new();
    export_node(pool, 1, dest, &mut files, 0)
}

fn export_node(
    pool: &ManagedPool,
    id: u64,
    path: &Path,
    files: &mut BTreeMap<u64, PathBuf>,
    depth: usize,
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    if depth > 1024 {
        bail!("export directory depth exceeds namespace limit");
    }
    let n = pool.fs.stat("live", id)?;
    match n.kind {
        NamespaceKind::Directory => {
            if depth > 0 {
                fs::create_dir(path)?;
            }
            let mut index = 0;
            loop {
                let (entries, more) = pool.fs.readdir_at("live", id, index, 64)?;
                index += entries.len() as u64;
                for (name, child) in entries {
                    export_node(
                        pool,
                        child,
                        &path.join(std::ffi::OsStr::from_bytes(&name)),
                        files,
                        depth + 1,
                    )?;
                }
                if !more {
                    break;
                }
            }
        }
        _ if n.links > 1 && files.contains_key(&id) => {
            fs::hard_link(&files[&id], path)?;
            return Ok(());
        }
        NamespaceKind::File => {
            let mut f = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?;
            let mut offset = 0;
            while offset < n.size {
                let bytes =
                    pool.fs
                        .read_at("live", id, offset, (n.size - offset).min(65536) as usize)?;
                if bytes.is_empty() {
                    bail!("short certified file read");
                }
                if bytes.iter().any(|&b| b != 0) {
                    f.seek(SeekFrom::Start(offset))?;
                    f.write_all(&bytes)?;
                }
                offset += bytes.len() as u64;
            }
            f.set_len(n.size)?;
        }
        NamespaceKind::Symlink => std::os::unix::fs::symlink(
            std::ffi::OsStr::from_bytes(&pool.fs.readlink("live", id)?),
            path,
        )?,
        kind => {
            let typ = match kind {
                NamespaceKind::Fifo => libc::S_IFIFO,
                NamespaceKind::CharDevice => libc::S_IFCHR,
                NamespaceKind::BlockDevice => libc::S_IFBLK,
                NamespaceKind::Socket => libc::S_IFSOCK,
                _ => unreachable!(),
            };
            let cpath = CString::new(path.as_os_str().as_bytes())?;
            if unsafe { libc::mknod(cpath.as_ptr(), typ | n.mode, n.rdev.into()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
    }
    if n.kind != NamespaceKind::Directory && n.links > 1 {
        files.insert(id, path.to_owned());
    }
    tree::lchown_path(path, n.uid, n.gid)?;
    if n.kind != NamespaceKind::Symlink {
        fs::set_permissions(path, fs::Permissions::from_mode(n.mode))?;
    }
    for name in pool.fs.listxattr("live", id)? {
        tree::write_xattr_nofollow(path, &name, &pool.fs.getxattr("live", id, &name)?)?;
    }
    let times = [n.atime_ns, n.mtime_ns].map(|ns| libc::timespec {
        tv_sec: (ns / 1_000_000_000) as _,
        tv_nsec: (ns % 1_000_000_000) as _,
    });
    let cpath = CString::new(path.as_os_str().as_bytes())?;
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            cpath.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn new_member(kind: BackendKind, path: &Path, image_size: Option<u64>) -> Result<()> {
    if kind == BackendKind::LoopBlock && !path.exists() {
        let f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        f.set_len(block_image_size(kind, image_size)?)?;
    } else if kind == BackendKind::RawBlock && image_size.is_some() {
        bail!("--image-size requires loop backend");
    }
    Ok(())
}

pub(super) fn evacuation_layout(
    pool: &ManagedPool,
    disk: &str,
) -> Result<crate::storage::raw::paged_metadata::objects::ObjectLayout> {
    let mut layout = pool.layout.clone();
    if !layout.devices.iter().any(|d| d == disk) {
        bail!("unknown member {disk}");
    }
    layout.devices.retain(|d| d != disk);
    if layout.devices.is_empty() {
        bail!("cannot remove the last member");
    }
    if layout.data_shards > 1 {
        layout.data_shards -= 1;
    } else {
        layout.parity_shards -= 1;
    }
    Ok(layout)
}

pub(super) fn evacuate(pool: &mut ManagedPool, disk: &str) -> Result<u64> {
    let layout = evacuation_layout(pool, disk)?;
    match pool.fs.evacuation_progress()? {
        None => {
            pool.fs.start_evacuation(disk, layout)?;
        }
        Some(p) if p.disk == disk && p.layout == layout => {}
        Some(_) => bail!("another evacuation is configured"),
    }
    loop {
        let p = pool.fs.evacuation_step(64)?;
        if p.complete {
            return Ok(p.migrated);
        }
    }
}

/// A file operand is an explicit pool selector, not an on-disk migration
/// marker. Existing directory-only commands can address a block pool
/// without a second command family.
pub(super) fn open_location(location: &Path, degraded: bool) -> Result<Option<ManagedPool>> {
    if location.is_file() {
        let selector = BackendArgs {
            pool_config: Some(location.to_owned()),
            ..Default::default()
        };
        return open(selector.resolve(BackendKind::LoopBlock)?, degraded).map(Some);
    }
    // A host volume is a directory whose members live under `.argosfs/host`.
    if let Some(paths) = host_pool_members(location)? {
        let mut pool = ManagedPool::open(BackendKind::Host, &paths, degraded)?;
        unlock_from_environment(&mut pool)?;
        return Ok(Some(pool));
    }
    Ok(None)
}

/// `ARGOSFS_KEY_FILE` has always supplied the CLI payload passphrase. Unlock
/// every still-locked epoch from it so existing automation keeps working.
pub(super) fn unlock_from_environment(pool: &mut ManagedPool) -> Result<()> {
    let Ok(path) = std::env::var("ARGOSFS_KEY_FILE") else {
        return Ok(());
    };
    if path.is_empty() {
        return Ok(());
    }
    let locked = pool.fs.locked_key_epochs()?;
    if locked.is_empty() {
        return Ok(());
    }
    let pass = zeroize::Zeroizing::new(
        fs::read_to_string(&path).with_context(|| format!("read key file {path}"))?,
    );
    for epoch in locked {
        pool.fs
            .unlock_epoch(epoch, pass.trim_end_matches(['\r', '\n']))?;
    }
    Ok(())
}

/// Member images of a host volume, or `None` when the directory is not one.
pub(super) fn host_pool_members(root: &Path) -> Result<Option<Vec<PathBuf>>> {
    let dir = crate::storage::backend::HostMemberBackend::directory(root);
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".img")
            && (name.starts_with("disk-")
                || (name.starts_with(".pending-")
                    && ManagedPool::initialized_host_candidate(&entry.path())))
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok((!paths.is_empty()).then_some(paths))
}
/// Add an image through the certified joint-quorum topology transaction.
/// The discoverable pending name is made durable before any disk publication.
/// After a crash, initialized pending members are included in epoch recovery.
pub(super) fn add_host_member(
    root: &Path,
    directory: Option<&Path>,
    capacity: Option<u64>,
    rebalance: bool,
) -> Result<String> {
    use std::os::unix::fs::{symlink, OpenOptionsExt};
    if !root.is_dir() {
        bail!("add-disk requires a host volume directory; use managed reconfigure for block pools");
    }
    let mut pool = open_location(root, false)?.context("not a segmented host volume")?;
    let before = pool.available.iter().cloned().collect::<BTreeSet<_>>();
    let bytes = capacity.unwrap_or(
        pool.member_devices()?
            .iter()
            .map(|d| d.capacity)
            .min()
            .context("empty pool")?,
    );
    if bytes < 16 * 1024 * 1024 {
        bail!("host member must be at least 16 MiB");
    }
    let dir = crate::storage::backend::HostMemberBackend::directory(root);
    let token = uuid::Uuid::new_v4();
    let pending = dir.join(format!(".pending-{token}.img"));
    let actual = if let Some(directory) = directory {
        let directory = fs::canonicalize(directory)?;
        if !directory.is_dir() {
            bail!("--path must be an existing directory");
        }
        directory.join(format!("argosfs-{}-{token}.img", pool.pool_uuid))
    } else {
        pending.clone()
    };
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&actual)?;
    file.set_len(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::File::open(actual.parent().context("member has no parent")?)?.sync_all()?;
    if actual != pending {
        symlink(&actual, &pending)?;
    }
    fs::File::open(&dir)?.sync_all()?;
    let k = u32::try_from(pool.layout.data_shards + 1)?;
    let m = u32::try_from(pool.layout.parity_shards)?;
    // Never delete a candidate after an ambiguous publication. Recovery
    // decides whether it belongs to the certified epoch.
    pool = pool.reconfigure(std::slice::from_ref(&pending), &[], k, m, None)?;
    let new = pool
        .available
        .iter()
        .find(|id| !before.contains(*id))
        .context("certified topology did not add a member")?
        .clone();
    if rebalance {
        reencode(&mut pool, None)?;
    }
    let final_path = dir.join(format!("{new}.img"));
    if final_path.exists() {
        bail!(
            "member is committed under {}; refusing to overwrite {}",
            pending.display(),
            final_path.display()
        );
    }
    fs::rename(&pending, &final_path)?;
    fs::File::open(&dir)?.sync_all()?;
    drop(pool);
    Ok(new)
}

pub(super) fn remove_host_member(root: &Path, disk: &str) -> Result<u64> {
    if !root.is_dir() {
        bail!(
            "remove-disk requires a host volume directory; use managed reconfigure for block pools"
        );
    }
    let mut pool = open_location(root, false)?.context("not a segmented host volume")?;
    let device = pool
        .member_devices()?
        .into_iter()
        .find(|d| d.device_id == disk)
        .context("unknown host member")?;
    let layout = evacuation_layout(&pool, disk)?;
    let rewritten = evacuate(&mut pool, disk)?;
    pool = pool.reconfigure(
        &[],
        &[disk.to_owned()],
        u32::try_from(layout.data_shards)?,
        u32::try_from(layout.parity_shards)?,
        None,
    )?;
    // Retain the detached physical image. Do not destroy user data, even if
    // the administrator supplied an external directory. The epoch no longer
    // needs it and the discovery name is removed only after certification.
    let dir = crate::storage::backend::HostMemberBackend::directory(root);
    if device.path.parent() != Some(dir.as_path()) {
        bail!("member was detached but its discovery path is not in the host directory");
    }
    let retired = dir.join(format!(".retired-{disk}-{}.img", uuid::Uuid::new_v4()));
    fs::rename(&device.path, &retired)?;
    fs::File::open(&dir)?.sync_all()?;
    drop(pool);
    Ok(rewritten)
}

pub(super) fn put(pool: &mut ManagedPool, local: &Path, path: &str) -> Result<()> {
    let mut file = fs::File::open(local)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("put requires a regular local file");
    }
    let (parent, name) = pool.fs.resolve_parent("live", path.as_bytes())?;
    pool.ensure_metadata_headroom(512)?;
    let id = match pool.fs.lookup("live", parent, name)? {
        Some(_) => pool.fs.resolve_path("live", path.as_bytes(), true)?,
        None => pool.fs.create(
            "live",
            parent,
            name,
            NamespaceKind::File,
            metadata.mode(),
            unsafe { libc::geteuid() },
            unsafe { libc::getegid() },
        )?,
    };
    if pool.fs.stat("live", id)?.kind != NamespaceKind::File {
        bail!("put target must be a regular file");
    }
    // Like an ordinary file copy, each bounded write is durable; a failure
    // can leave a partially copied destination but cannot expose uncommitted
    // data or replace other hard links with a different inode.
    let mut buffer = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        pool.ensure_metadata_headroom(512)?;
        pool.fs
            .write_at("live", id, offset, &buffer[..n], &pool.layout)?;
        offset = offset
            .checked_add(n as u64)
            .context("file length overflow")?;
        pool.fs.maintenance_step()?;
    }
    pool.fs.truncate("live", id, offset, &pool.layout)?;
    pool.fs.sync()?;
    Ok(())
}
pub(super) fn copy_out(pool: &ManagedPool, path: &str, out: &mut impl io::Write) -> Result<()> {
    let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
    let n = pool.fs.stat("live", id)?;
    if n.kind != NamespaceKind::File {
        bail!("copy source is not a regular file");
    }
    let mut offset = 0;
    while offset < n.size {
        let data = pool.fs.read_at(
            "live",
            id,
            offset,
            (n.size - offset).min(64 * 1024) as usize,
        )?;
        if data.is_empty() {
            bail!("short certified file read");
        }
        out.write_all(&data)?;
        offset += data.len() as u64;
    }
    Ok(())
}
pub(super) fn list(pool: &ManagedPool, path: &str, json_output: bool) -> Result<()> {
    let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
    let mut cursor = 0;
    let mut first = true;
    if json_output {
        print!("[");
    }
    loop {
        let (page, more) = pool.fs.readdir_at("live", id, cursor, 64)?;
        cursor += page.len() as u64;
        for (name, id) in page {
            let n = pool.fs.stat("live", id)?;
            if json_output {
                if !first {
                    print!(",");
                }
                print!(
                    "{}",
                    json!({"name":String::from_utf8_lossy(&name),"name_bytes":name,"inode":n})
                );
            } else {
                println!(
                    "{}\t{:?}\t{:o}\t{}",
                    id,
                    n.kind,
                    n.mode,
                    String::from_utf8_lossy(&name)
                );
            }
            first = false;
        }
        if !more {
            break;
        }
    }
    if json_output {
        println!("]");
    }
    Ok(())
}

/// Complete or resume a persistent object sweep; historical objects are
/// covered once regardless of their namespace or snapshot references.
pub(super) fn scrub(
    pool: &mut ManagedPool,
) -> Result<crate::storage::raw::paged_metadata::objects::ScrubProgress> {
    if !pool.fs.locked_key_epochs()?.is_empty() {
        bail!("scrub requires all registered payload keys");
    }
    pool.ensure_metadata_headroom(512)?;
    if pool.fs.scrub_progress()?.is_none_or(|p| p.complete) {
        let layout =
            (pool.available.len() == pool.layout.devices.len()).then(|| pool.layout.clone());
        pool.fs.start_scrub(layout)?;
    }
    loop {
        pool.ensure_metadata_headroom(512)?;
        let (progress, _) = pool.fs.scrub_step(64)?;
        if progress.complete {
            pool.fs.sync()?;
            return Ok(progress);
        }
        pool.fs.maintenance_step()?;
    }
}

pub(super) fn reencode(pool: &mut ManagedPool, member: Option<&str>) -> Result<u64> {
    if !pool.fs.locked_key_epochs()?.is_empty() {
        bail!("rebalance requires all registered payload keys");
    }
    if pool.fs.scrub_progress()?.is_some_and(|p| !p.complete)
        || pool.fs.evacuation_progress()?.is_some_and(|p| !p.complete)
    {
        bail!("finish active maintenance before rebalance");
    }
    let mut cursor = None;
    let mut migrated = 0;
    loop {
        let (objects, more) = pool.fs.objects_page(cursor, 32)?;
        for object in objects {
            cursor = Some(object.id);
            if member.is_some_and(|member| {
                object
                    .placement
                    .encoding
                    .shards
                    .iter()
                    .any(|shard| shard.disk_id == member)
            }) {
                continue;
            }
            pool.ensure_metadata_headroom(512)?;
            pool.fs.reencode_object(object.id, &pool.layout)?;
            migrated += 1;
        }
        pool.fs.maintenance_step()?;
        if !more {
            break;
        }
    }
    pool.fs.sync()?;
    Ok(migrated)
}

/// Offline maintenance cycle for a certified pool.
///
/// Order matters: an active evacuation is finished before anything else,
/// because it is the only action that resolves an already-degraded pool.
/// Health-triggered evacuation, the periodic scrub schedule and the tier
/// policy are the policy-driven parts; all of them only act when the policy
/// actually asks for them.
pub(super) fn autopilot(
    pool: &mut ManagedPool,
    policy: &AutopilotPolicy,
    dry_run: bool,
) -> Result<serde_json::Value> {
    use crate::control::autopilot::AutopilotMode;
    policy.validate()?;
    let scrub = pool.fs.scrub_progress()?;
    let evacuation = pool.fs.evacuation_progress()?;
    let locked = pool.fs.locked_key_epochs()?;
    let audit = pool.fs.audit()?;
    let mut pause = None;
    if matches!(policy.mode, AutopilotMode::Observe) {
        pause = Some("observe policy");
    } else if !locked.is_empty() {
        pause = Some("payload keys are locked");
    } else if policy.background_io.pause_if_foreground_p99_ms.is_some()
        && !crate::control::autopilot::has_latency_telemetry()
    {
        pause = Some("requested latency pause needs certified-engine telemetry");
    } else if policy
        .background_io
        .pause_if_loadavg_gt
        .is_some_and(|limit| {
            fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
                .is_none_or(|load| load > limit)
        })
    {
        pause = Some("load average unavailable or over policy threshold");
    }
    // Health-triggered evacuation of a predicted-failing member. A missing
    // member cannot be evacuated (its data is already gone), so this only
    // applies to present members the health model flags.
    let health = pool.member_health()?;
    let degraded = health
        .iter()
        .any(|disk| disk.status != crate::types::DiskStatus::Online);
    // Do not attempt to evacuate another member from an incomplete pool;
    // its replacement must restore the certified voting set first.
    let failing = if pool.available.len() == pool.layout.devices.len()
        && (!policy.failure_handling.require_degraded || degraded)
    {
        health
            .iter()
            .find(|disk| {
                pool.available.contains(&disk.id)
                    && (disk.status != crate::types::DiskStatus::Online
                        || disk.predicted_failure
                        || disk.risk_score >= policy.failure_handling.risk_threshold)
            })
            .map(|disk| disk.id.clone())
    } else {
        None
    };
    let budget = match policy.mode {
        AutopilotMode::Observe => 0,
        AutopilotMode::Safe => 1,
        AutopilotMode::Balanced => 8,
        AutopilotMode::Aggressive => 16,
    };
    // Scrub is due when the policy asks for it and either no sweep exists or
    // the last one finished longer ago than the configured interval.
    // A pool that has never been scrubbed gets one automatically. A finished
    // sweep is only repeated once its recorded completion time is older than
    // the configured interval; restarting every cycle would never converge.
    let scrub_due =
        |scrub: &Option<crate::storage::raw::paged_metadata::objects::ScrubProgress>| {
            let Some(progress) = scrub else {
                return true;
            };
            let Some(interval) = policy.scrub.interval_seconds else {
                return false;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            progress.complete
                && progress.completed_at_ns.is_none_or(|done| {
                    now.saturating_sub(done) >= interval.saturating_mul(1_000_000_000)
                })
        };
    let planned = if pause.is_some() {
        "observe"
    } else if evacuation.as_ref().is_some_and(|p| !p.complete) {
        "resume-evacuation"
    } else if scrub.as_ref().is_some_and(|p| !p.complete) {
        "resume-scrub"
    } else if failing
        .as_ref()
        .is_some_and(|_| policy.failure_handling.evacuate_predicted_failure)
    {
        "start-evacuation"
    } else if scrub_due(&scrub) {
        "start-scrub"
    } else if policy.placement.boot_critical_tier.is_some()
        || policy.placement.cold_after_seconds.is_some()
        || policy.placement.hot_max_bytes.is_some()
        || !policy.paths.boot_critical.is_empty()
        || !policy.paths.cold_candidates.is_empty()
    {
        "apply-tier-policy"
    } else {
        "collect-retired"
    };
    let mut result = serde_json::Value::Null;
    if !dry_run && pause.is_none() {
        pool.ensure_metadata_headroom(512)?;
        match planned {
            "resume-evacuation" => {
                result = json!(pool.fs.evacuation_step(budget)?);
            }
            "resume-scrub" => {
                result = json!(pool.fs.scrub_step(budget)?.0);
            }
            "start-scrub" => {
                result = json!(pool.fs.start_scrub(Some(pool.layout.clone()))?);
            }
            "start-evacuation" => {
                let disk = failing
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("no failing member selected"))?;
                let layout = evacuation_layout(pool, disk)?;
                result = json!(pool.fs.start_evacuation(disk, layout)?);
            }
            "apply-tier-policy" => {
                let tier = crate::control::autopilot::TierPolicy {
                    policies: policy.placement.clone(),
                    paths: policy.paths.clone(),
                };
                result = json!(pool.fs.apply_tier_policy(&tier)?);
            }
            "collect-retired" => {}
            _ => unreachable!(),
        }
        let collected = pool.fs.maintenance_step()?;
        pool.fs.sync()?;
        result = json!({"progress":result,"collected":collected});
    }
    // Telemetry after the cycle, so an executed migration is visible in the
    // same report instead of the state that only justified the decision.
    let after = if dry_run || pause.is_some() {
        audit.clone()
    } else {
        pool.fs.audit()?
    };
    let telemetry = json!({
        "tiers": after.tiers,
        "free_bytes": after.free_bytes,
        "owned_extents": after.owned_extents,
        "retired_placements": after.retired_placements,
        "failing_member": failing,
    });
    Ok(
        json!({"health":{"volume_uuid":pool.pool_uuid,"txid":pool.fs.txid(),"capacity":pool.fs.capacity_usage()?,"available_members":pool.available,"locked_key_epochs":locked,"disk_health":health},"telemetry":telemetry,"planner":{"adaptive_mode":policy.mode,"pause_reason":pause,"budget":budget},"decisions":[{"target":"object-graph","chosen_action":planned,"executed":!dry_run && pause.is_none()}],"result":result}),
    )
}
