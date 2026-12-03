//! Versioned authenticated record envelope and record-reader interface.
use super::{CertifiedReader, ScanPage, ScanWindow, TypedKey, TypedMetadata};
use crate::error::{ArgosError, Result};
use serde::{de::DeserializeOwned, Serialize};

const MAGIC: &[u8; 4] = b"ARV3";
/// Frozen schema of the currently deployed record types. A new revision of
/// one record type does not change the versions of other types.
pub const BASE_RECORD_SCHEMA: u16 = 2;
const MAX_RECORD: usize = 128 * 1024 * 1024;
const HEADER: usize = 12;

/// Canonical positional wire encoding for internal hot records. The explicit
/// schema uses little-endian, varint encoding; enums/fields have fixed order.
/// Cold records with human-readable serde attributes use the separate JSON codec.
pub(super) fn canonical_binary(value: &impl Serialize) -> Result<Vec<u8>> {
    let out = postcard::to_allocvec(value)
        .map_err(|e| ArgosError::Invalid(format!("binary metadata encode: {e}")))?;
    if out.len() > MAX_RECORD {
        return Err(ArgosError::FileTooLarge("certified metadata record".into()));
    }
    Ok(out)
}

pub(super) fn encode_binary_record(value: &impl Serialize) -> Result<Vec<u8>> {
    encode_binary_record_schema(BASE_RECORD_SCHEMA, value)
}

pub fn encode_binary_record_schema(schema: u16, value: &impl Serialize) -> Result<Vec<u8>> {
    encode_binary_payload_schema(schema, canonical_binary(value)?)
}

pub(super) fn encode_binary_payload(payload: Vec<u8>) -> Result<Vec<u8>> {
    encode_binary_payload_schema(BASE_RECORD_SCHEMA, payload)
}

fn encode_binary_payload_schema(schema: u16, payload: Vec<u8>) -> Result<Vec<u8>> {
    if payload.len() > MAX_RECORD {
        return Err(ArgosError::FileTooLarge("certified metadata record".into()));
    }
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&schema.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// A record envelope separates the schema version from page format. Unknown
/// versions/codecs fail closed. Length is authenticated by the containing tree.
pub fn encode_record(value: &impl Serialize) -> Result<Vec<u8>> {
    encode_record_schema(BASE_RECORD_SCHEMA, value)
}

pub fn encode_record_schema(schema: u16, value: &impl Serialize) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(value)?;
    if json.len() > MAX_RECORD {
        return Err(ArgosError::FileTooLarge("certified metadata record".into()));
    }
    let size = json.len();
    let (codec, payload) = if size >= 512 {
        let compressed = lz4_flex::compress(&json);
        if compressed.len() < size {
            (1u16, compressed)
        } else {
            (0u16, json)
        }
    } else {
        (0u16, json)
    };
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&schema.to_le_bytes());
    out.extend_from_slice(&codec.to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Inspect the authenticated envelope before selecting a record-specific decoder.
/// Callers must dispatch explicitly and must not guess at unknown schemas.
pub fn record_schema(bytes: &[u8]) -> Result<u16> {
    if bytes.len() < HEADER || &bytes[..4] != MAGIC {
        return Err(ArgosError::CorruptedMetadata(
            "invalid certified metadata record envelope".into(),
        ));
    }
    Ok(u16::from_le_bytes(bytes[4..6].try_into().unwrap()))
}

pub fn decode_record<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    decode_record_schema(BASE_RECORD_SCHEMA, bytes)
}

pub fn decode_record_schema<T: DeserializeOwned>(schema: u16, bytes: &[u8]) -> Result<T> {
    let corrupt =
        || ArgosError::CorruptedMetadata("invalid certified metadata record envelope".into());
    let version = record_schema(bytes)?;
    if version != schema {
        return Err(ArgosError::IncompatibleFormat(format!(
            "certified record version {version}"
        )));
    }
    let codec = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
    let size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let payload = &bytes[HEADER..];
    if size > MAX_RECORD || payload.len() > MAX_RECORD {
        return Err(corrupt());
    }
    match codec {
        0 if payload.len() == size => Ok(serde_json::from_slice(payload)?),
        1 if payload.len() < size => {
            let decoded = lz4_flex::decompress(payload, size).map_err(|_| corrupt())?;
            if decoded.len() != size {
                return Err(corrupt());
            }
            Ok(serde_json::from_slice(&decoded)?)
        }
        2 if payload.len() == size => {
            let (value, rest) = postcard::take_from_bytes(payload).map_err(|_| corrupt())?;
            if !rest.is_empty() {
                return Err(corrupt());
            }
            Ok(value)
        }
        0..=2 => Err(corrupt()),
        _ => Err(ArgosError::IncompatibleFormat(format!(
            "certified record codec {codec}"
        ))),
    }
}

pub trait RecordRead {
    fn get_record(&self, key: TypedKey) -> Result<Option<Vec<u8>>>;
    fn scan_records(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>>;
}

impl RecordRead for TypedMetadata {
    fn get_record(&self, key: TypedKey) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }
    fn scan_records(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>> {
        self.scan(window)
    }
}

impl RecordRead for CertifiedReader<TypedKey> {
    fn get_record(&self, key: TypedKey) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }
    fn scan_records(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>> {
        self.scan(window)
    }
}

#[cfg(test)]
/// Stable logical domains; unknown domains are not interpreted by this layer.
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Domain {
    Header = 1,
    Inode = 2,
    Dirent = 3,
    Xattr = 4,
    Block = 5,
    Parent = 6,
    Disk = 7,
    DataAllocator = 8,
    DataFree = 9,
    FileIndex = 10,
    Quota = 11,
    MemberReference = 12,
    Event = 13,
    Snapshot = 14,
    QuotaMembership = 15,
    Statistics = 16,
    SnapshotPin = super::SNAPSHOT_PIN_DOMAIN,
}

#[cfg(test)]
impl Domain {
    pub fn prefix(self) -> TypedKey {
        TypedKey::new(self as u16, &[]).expect("constant domain")
    }
    pub fn inode_prefix(self, ino: u64) -> TypedKey {
        TypedKey::new(self as u16, &ino.to_be_bytes()).expect("fixed inode key")
    }
    pub fn inode_name(self, ino: u64, name: &[u8]) -> Result<TypedKey> {
        let mut bytes = ino.to_be_bytes().to_vec();
        bytes.extend_from_slice(name);
        TypedKey::new(self as u16, &bytes)
    }
    pub fn inode_offset(self, ino: u64, offset: u64) -> TypedKey {
        let mut bytes = ino.to_be_bytes().to_vec();
        bytes.extend_from_slice(&offset.to_be_bytes());
        TypedKey::new(self as u16, &bytes).expect("fixed extent key")
    }
    pub fn parent(child: u64, parent: u64, name: &[u8]) -> Result<TypedKey> {
        let mut bytes = child.to_be_bytes().to_vec();
        bytes.extend_from_slice(&parent.to_be_bytes());
        bytes.extend_from_slice(name);
        TypedKey::new(Self::Parent as u16, &bytes)
    }
    pub fn member_block(id: &str, ino: u64, offset: u64) -> Result<TypedKey> {
        let prefix = Self::MemberReference.disk(id, None)?;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(&ino.to_be_bytes());
        bytes.extend_from_slice(&offset.to_be_bytes());
        TypedKey::from_bytes(bytes)
    }

    /// Length-prefix device IDs so variable-length IDs cannot collide with
    /// their offset suffix. Ordering within an individual device is numeric.
    pub fn disk(self, id: &str, offset: Option<u64>) -> Result<TypedKey> {
        let size = u16::try_from(id.len())
            .map_err(|_| ArgosError::Invalid("metadata device ID too long".into()))?;
        let mut bytes = size.to_be_bytes().to_vec();
        bytes.extend_from_slice(id.as_bytes());
        if let Some(offset) = offset {
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
        TypedKey::new(self as u16, &bytes)
    }
}
