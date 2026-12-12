#![no_main]
mod tree_fixture;
use argosfs::storage::raw::paged_metadata::{
    objects::{ManagedFilesystem, NamespaceKind},
    TypedKey, TypedMetadata,
};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;
use tree_fixture::Memory;

fuzz_target!(|data: &[u8]| {
    let io = Memory::new();
    let tree = TypedMetadata::format(
        io.clone(),
        [17; 16],
        Memory::arenas(),
        Memory::write_layout(),
    )
    .unwrap();
    let mut fs = ManagedFilesystem::initialize(tree, Memory::regions()).unwrap();
    let mut oracle = BTreeMap::new();
    for chunk in data.chunks(17).take(32) {
        let name = format!("f{:02x}", chunk[0] % 32);
        let exists = fs.lookup("live", 1, name.as_bytes()).unwrap().is_some();
        if chunk[0] & 3 != 0 {
            if !exists {
                let id = fs
                    .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o600, 0, 0)
                    .unwrap();
                oracle.insert(name, id);
            }
        } else if exists {
            fs.unlink("live", 1, name.as_bytes()).unwrap();
            oracle.remove(&name);
        }
    }
    let txid = fs.txid();
    fs.audit().unwrap();
    drop(fs);
    let _ = TypedKey::new(42, b"ok").unwrap();
    let fs = ManagedFilesystem::open(
        TypedMetadata::open(io, [17; 16], Memory::arenas(), 0, Memory::write_layout()).unwrap(),
    )
    .unwrap();
    assert_eq!(fs.txid(), txid);
    for (name, id) in &oracle {
        assert_eq!(fs.lookup("live", 1, name.as_bytes()).unwrap(), Some(*id));
    }
    fs.audit().unwrap();
});
