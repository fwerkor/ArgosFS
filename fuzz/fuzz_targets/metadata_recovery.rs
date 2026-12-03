#![no_main]
mod tree_fixture;
use argosfs::storage::raw::paged_metadata::{TypedKey, TypedMetadata};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;
use tree_fixture::Memory;

fuzz_target!(|data: &[u8]| {
    let io = Memory::new();
    let mut tree = TypedMetadata::format(io.clone(), [18; 16], Memory::arenas()).unwrap();
    let key = TypedKey::new(42, b"durable").unwrap();
    tree.commit(&BTreeMap::from([(key.clone(), Some(b"baseline".to_vec()))]))
        .unwrap();
    let before = tree.txid();
    let candidate = data.get(2..).unwrap_or_default();
    let candidate = candidate[..candidate.len().min(8192)].to_vec();
    io.arm(
        usize::from(data.first().copied().unwrap_or(0) % 3),
        usize::from(data.get(1).copied().unwrap_or(0) % 64),
    );
    let result = tree.commit(&BTreeMap::from([(key.clone(), Some(candidate.clone()))]));
    drop(tree);
    io.disarm();
    let mut tree = TypedMetadata::open(io, [18; 16], Memory::arenas()).unwrap();
    let value = tree.get(key.clone()).unwrap().unwrap();
    if result.is_ok() {
        assert_eq!(tree.txid(), before + 1);
        assert_eq!(value, candidate);
    } else {
        assert!(tree.txid() == before || tree.txid() == before + 1);
        assert_eq!(
            value,
            if tree.txid() == before {
                b"baseline".to_vec()
            } else {
                candidate
            }
        );
    }
    for result in tree.repair_stale().unwrap().values() {
        assert!(result.is_ok());
    }
    assert!(tree.audit_allocators().values().all(Result::is_ok));
});
