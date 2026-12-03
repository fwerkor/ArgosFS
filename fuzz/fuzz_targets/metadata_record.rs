#![no_main]
use argosfs::storage::raw::paged_metadata::{
    typed::{decode_record, encode_record},
    TreeKey, TypedKey,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let data = &input[..input.len().min(65536)];
    if let Ok(value) = decode_record::<serde_json::Value>(data) {
        let round: serde_json::Value = decode_record(&encode_record(&value).unwrap()).unwrap();
        assert_eq!(value, round);
    }
    let value = (data.to_vec(), data.len());
    let encoded = encode_record(&value).unwrap();
    assert_eq!(decode_record::<(Vec<u8>, usize)>(&encoded).unwrap(), value);
    if let Ok(key) = TypedKey::from_bytes(data.to_vec()) {
        let mut wire = Vec::new();
        key.encode_key(&mut wire);
        let mut cursor = wire.as_slice();
        assert_eq!(TypedKey::decode_key(&mut cursor).unwrap(), key);
        assert!(cursor.is_empty());
    }
});
