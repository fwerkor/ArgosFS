//! Shared-object and namespace-view lifecycle oracle. The expected bytes
//! belong to the test, not to the filesystem's mapping or reference counts.
use crate::{
    certified,
    combinations::{bytes, TEST_KEY},
};
use anyhow::{ensure, Result};
use argosfs::{ArgosError, Volume};
use std::collections::BTreeMap;

const DIR: &str = "/history";
const A: &str = "/history/a";
const B: &str = "/history/b";
const C: &str = "/history/c";
const SNAP: &str = "atest-history-parent";
const CHILD: &str = "atest-history-child";
const CLONE: &str = "atest-history-clone";

type Contents = BTreeMap<&'static str, Vec<u8>>;

pub struct History {
    views: BTreeMap<&'static str, Contents>,
}

impl History {
    pub fn create(fs: &Volume, seed: u64) -> Result<Self> {
        let block = fs.inspect(|p| Ok(p.fs.block_size()))? as usize;
        let original = bytes(seed, 3 * block);
        fs.mkdir(DIR, 0o755)?;
        fs.write_file(A, &original, 0o600)?;
        fs.write_file(B, &[], 0o600)?;
        fs.write_file(C, &original, 0o600)?;
        fs.sync()?;
        let a = fs.resolve_path(A, true)?;
        let b = fs.resolve_path(B, true)?;
        let c = fs.resolve_path(C, true)?;
        fs.transact(|p| {
            let cloned =
                p.fs.clone_aligned_range("live", (a, 0), (b, 0), original.len() as u64, &p.layout)?;
            if cloned != Some(original.len()) {
                return Err(ArgosError::Message("aligned clone not shared".into()));
            }
            p.fs.deduplicate_files(256)?;
            p.fs.sync()
        })?;
        for offset in (0..original.len()).step_by(block) {
            let id = |ino| -> Result<u64> {
                Ok(fs
                    .file_object(ino, offset as u64)?
                    .ok_or_else(|| anyhow::anyhow!("missing shared block"))?
                    .id)
            };
            ensure!(
                id(a)? == id(b)? && id(a)? == id(c)?,
                "reflink or dedup did not share objects"
            );
        }
        let base = Contents::from([
            (A, original.clone()),
            (B, original.clone()),
            (C, original.clone()),
        ]);
        fs.transact(|p| {
            p.fs.fork_view("live", SNAP, false)?;
            p.fs.fork_view(SNAP, CHILD, false)?;
            p.fs.fork_view(SNAP, CLONE, true)?;
            Ok(())
        })?;
        let mut history = Self {
            views: BTreeMap::from([
                ("live", base.clone()),
                (SNAP, base.clone()),
                (CHILD, base.clone()),
                (CLONE, base.clone()),
            ]),
        };
        let patch = bytes(seed ^ 0x792a, block / 2 + 3);
        let offset = block - 2;
        ensure!(
            fs.write_inode_range(a, offset as u64, &patch)? == patch.len(),
            "short COW write"
        );
        history.views.get_mut("live").unwrap().get_mut(A).unwrap()[offset..offset + patch.len()]
            .copy_from_slice(&patch);
        let hole_start = block / 2 + 1;
        let hole_len = block + 5;
        fs.transact(|p| {
            p.fs.punch_hole("live", b, hole_start as u64, hole_len as u64, &p.layout)
        })?;
        history.views.get_mut("live").unwrap().get_mut(B).unwrap()
            [hole_start..hole_start + hole_len]
            .fill(0);
        fs.transact(|p| {
            p.fs.write_at(CLONE, c, 0, &patch, &p.layout)?;
            Ok(())
        })?;
        history.views.get_mut(CLONE).unwrap().get_mut(C).unwrap()[..patch.len()]
            .copy_from_slice(&patch);
        ensure!(
            fs.transact(|p| p.fs.write_at(SNAP, a, 0, b"forbidden", &p.layout))
                .is_err(),
            "immutable snapshot accepted a write"
        );
        history.verify(fs)?;
        fs.transact(|p| {
            p.fs.rollback(CLONE, CHILD)?;
            p.fs.delete_view(SNAP)?;
            Ok(())
        })?;
        history.views.insert(CLONE, base);
        history.views.remove(SNAP);
        // The child and clone remain live when the parent view disappears.
        certified::collect(fs)?;
        history.verify(fs)?;

        // Sparse offsets must never require materializing the intervening GiB.
        let sparse = "/history/sparse";
        fs.write_file(sparse, &[], 0o600)?;
        let ino = fs.resolve_path(sparse, true)?;
        let far = (1u64 << 32) + block as u64;
        let tail = bytes(seed ^ 0x193, 17);
        fs.write_inode_range(ino, far, &tail)?;
        fs.sync()?;
        fs.inspect(|p| {
            if p.fs.stat("live", ino)?.size != far + tail.len() as u64
                || p.fs.read_at("live", ino, far - 17, 17)? != vec![0; 17]
                || p.fs.read_at("live", ino, far, 17)? != tail
                || p.fs.seek_data_or_hole("live", ino, 0, libc::SEEK_HOLE)? != 0
                || p.fs.seek_data_or_hole("live", ino, 0, libc::SEEK_DATA)? != far
            {
                return Err(ArgosError::Message("sparse mapping mismatch".into()));
            }
            Ok(())
        })?;
        fs.transact(|p| p.fs.punch_hole("live", ino, far, block as u64, &p.layout))?;
        ensure!(
            fs.inspect(|p| Ok(p.fs.read_at("live", ino, far, 17)? == vec![0; 17]))?,
            "sparse punch changed wrong extent"
        );
        fs.unlink_path(sparse)?;

        // Nested namespace mutations include cross-directory hard links,
        // directory rename and atomic exchange with independently known bytes.
        fs.mkdir("/history/left", 0o755)?;
        fs.mkdir("/history/right", 0o755)?;
        fs.write_file("/history/left/file", b"left", 0o600)?;
        fs.write_file("/history/right/file", b"right", 0o600)?;
        let left = fs.resolve_path("/history/left/file", false)?;
        let right = fs.resolve_path("/history/right/file", false)?;
        fs.link_at(
            left,
            fs.resolve_path("/history/right", true)?,
            std::ffi::OsStr::new("alias"),
        )?;
        fs.exchange_paths("/history/left/file", "/history/right/file")?;
        fs.rename_path("/history/right", "/history/moved")?;
        ensure!(
            fs.resolve_path("/history/left/file", false)? == right
                && fs.resolve_path("/history/moved/file", false)? == left
                && fs.resolve_path("/history/moved/alias", false)? == left
                && fs.read_file("/history/left/file", false)? == b"right"
                && fs.read_file("/history/moved/file", false)? == b"left",
            "cross-directory exchange or rename mismatch"
        );
        for path in [
            "/history/left/file",
            "/history/moved/file",
            "/history/moved/alias",
        ] {
            fs.unlink_path(path)?;
        }
        fs.rmdir_path("/history/left")?;
        fs.rmdir_path("/history/moved")?;

        // Rotate an already encrypted pool with existing snapshots and data.
        // The fixture uses the common disposable passphrase for each epoch.
        if let Some(old) = fs.inspect(|p| p.fs.active_key_epoch())? {
            let next = fs.transact(|p| p.fs.add_key_epoch(TEST_KEY))?;
            ensure!(next > old, "key epoch did not advance");
            ensure!(
                fs.transact(|p| p.fs.retire_key_epoch(old)).is_err(),
                "retired a referenced key"
            );
            fs.transact(|p| {
                p.fs.start_rekey(p.layout.clone())?;
                while !p.fs.scrub_step(16)?.0.complete {}
                let progress =
                    p.fs.scrub_progress()?
                        .ok_or_else(|| ArgosError::Message("missing rekey progress".into()))?;
                if progress.failed != 0 {
                    return Err(ArgosError::Message("rekey reported failures".into()));
                }
                Ok(())
            })?;
            certified::collect(fs)?;
            fs.transact(|p| p.fs.retire_key_epoch(old))?;
            ensure!(
                fs.inspect(|p| Ok(p.fs.active_key_epoch()? == Some(next)))?,
                "active key changed"
            );
        }
        fs.sync()?;
        history.verify(fs)?;
        Ok(history)
    }

    pub fn verify(&self, fs: &Volume) -> Result<()> {
        for (&view, files) in &self.views {
            for (&path, expected) in files {
                let actual = fs.inspect(|p| {
                    let id = p.fs.resolve_path(view, path.as_bytes(), false)?;
                    let size = p.fs.stat(view, id)?.size;
                    Ok((size, p.fs.read_at(view, id, 0, expected.len())?))
                })?;
                ensure!(
                    actual.0 == expected.len() as u64 && actual.1 == *expected,
                    "history mismatch: {view}:{path}"
                );
            }
        }
        Ok(())
    }

    pub fn remove(self, fs: &Volume) -> Result<()> {
        self.verify(fs)?;
        for view in self.views.keys().filter(|&&v| v != "live") {
            fs.transact(|p| p.fs.delete_view(view))?;
        }
        for path in [A, B, C] {
            fs.unlink_path(path)?;
        }
        fs.rmdir_path(DIR)?;
        certified::collect(fs)?;
        Ok(())
    }
}
