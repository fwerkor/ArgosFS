#![no_main]
mod tree_fixture;
use argosfs::storage::raw::paged_metadata::{
    objects::{DataRegion, ManagedFilesystem, NamespaceKind},
    TypedMetadata,
};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeSet;
use tree_fixture::Memory;

fuzz_target!(|data: &[u8]| {
    let io = Memory::new();
    // Reserve a metadata prefix and a separate data region in each member.
    let mut arenas = Memory::arenas();
    for a in &mut arenas {
        a.length /= 2;
    }
    let regions = arenas
        .iter()
        .map(|a| DataRegion {
            disk_id: a.disk_id.clone(),
            start: a.length,
            end: a.length * 2,
            block_size: 4096,
            additional: Vec::new(),
        })
        .collect();
    let tree = TypedMetadata::format(io.clone(), [19; 16], arenas.clone()).unwrap();
    let mut fs = ManagedFilesystem::initialize(tree, regions).unwrap();
    let mut oracle = BTreeSet::new();
    for &op in data.iter().take(24) {
        let name = [b'f', b'a' + op % 8];
        let before = fs.txid();
        if op & 8 == 0 {
            let r = fs.create("live", 1, &name, NamespaceKind::File, 0o600, 0, 0);
            assert_eq!(r.is_ok(), oracle.insert(name.to_vec()));
        } else {
            let r = fs.unlink("live", 1, &name);
            assert_eq!(r.is_ok(), oracle.remove(name.as_slice()));
        }
        if fs.txid() == before {
            assert_eq!(
                fs.lookup("live", 1, &name).unwrap().is_some(),
                oracle.contains(name.as_slice())
            );
        }
    }
    let txid = fs.txid();
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(TypedMetadata::open(io, [19; 16], arenas).unwrap()).unwrap();
    assert_eq!(fs.txid(), txid);
    let (entries, more) = fs.readdir("live", 1, None, 32).unwrap();
    assert!(!more);
    assert_eq!(
        entries
            .into_iter()
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>(),
        oracle
    );
    fs.audit().unwrap();
});
