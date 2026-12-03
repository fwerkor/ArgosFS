#![no_main]
mod tree_fixture;
use argosfs::storage::raw::paged_metadata::{TypedKey, TypedMetadata};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;
use tree_fixture::Memory;

fuzz_target!(|data: &[u8]| {
    let io = Memory::new();
    let mut tree = TypedMetadata::format(io.clone(), [17; 16], Memory::arenas()).unwrap();
    let mut oracle = BTreeMap::new();
    for chunk in data.chunks(17).take(32) {
        let k = TypedKey::new(42, &chunk[..1]).unwrap();
        let v = (chunk[0] & 3 != 0).then(|| chunk[1..].repeat(1 + usize::from(chunk[0] % 64)));
        tree.commit(&BTreeMap::from([(k.clone(), v.clone())]))
            .unwrap();
        if let Some(v) = v {
            oracle.insert(k, v);
        } else {
            oracle.remove(&k);
        }
    }
    assert_eq!(tree.records().unwrap(), oracle);
    let txid = tree.txid();
    drop(tree);
    let tree = TypedMetadata::open(io, [17; 16], Memory::arenas()).unwrap();
    assert_eq!(tree.txid(), txid);
    assert_eq!(tree.records().unwrap(), oracle);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
});
