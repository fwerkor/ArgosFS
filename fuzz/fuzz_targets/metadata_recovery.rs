#![no_main]
mod tree_fixture;
use argosfs::storage::raw::paged_metadata::{
    objects::{ManagedFilesystem, NamespaceKind},
    TypedMetadata,
};
use libfuzzer_sys::fuzz_target;
use tree_fixture::Memory;

fuzz_target!(|data: &[u8]| {
    let io = Memory::new();
    let tree = TypedMetadata::format(
        io.clone(),
        [18; 16],
        Memory::arenas(),
        Memory::write_layout(),
    )
    .unwrap();
    let mut fs = ManagedFilesystem::initialize(tree, Memory::regions()).unwrap();
    fs.create("live", 1, b"baseline", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let before = fs.txid();
    io.arm(
        usize::from(data.first().copied().unwrap_or(0) % 3),
        usize::from(data.get(1).copied().unwrap_or(0) % 64),
    );
    let result = fs.create("live", 1, b"candidate", NamespaceKind::File, 0o600, 0, 0);
    drop(fs);
    io.disarm();
    let mut fs = ManagedFilesystem::open(
        TypedMetadata::open(io, [18; 16], Memory::arenas(), 0, Memory::write_layout()).unwrap(),
    )
    .unwrap();
    assert!(fs.lookup("live", 1, b"baseline").unwrap().is_some());
    if result.is_ok() {
        assert_eq!(fs.txid(), before + 1);
        assert!(fs.lookup("live", 1, b"candidate").unwrap().is_some());
    } else {
        assert!(fs.txid() == before || fs.txid() == before + 1);
    }
    for res in fs.repair_metadata_members().unwrap().values() {
        assert!(res.is_ok());
    }
    fs.audit().unwrap();
});
