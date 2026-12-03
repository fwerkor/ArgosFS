use super::*;

#[test]
fn superblock_round_trips_and_detects_corruption() {
    let sb = RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        64 * 1024 * 1024,
        "capos-root".to_string(),
    )
    .unwrap();
    let mut encoded = sb.encode();
    assert_eq!(RawSuperblock::decode(&encoded).unwrap(), sb);
    encoded[400] ^= 0x55;
    assert!(matches!(
        RawSuperblock::decode(&encoded).unwrap_err(),
        ArgosError::Checksum(_)
    ));
}

#[test]
fn superblock_rejects_unknown_required_features_and_overlapping_regions() {
    let mut sb = RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        64 * 1024 * 1024,
        "capos-root".to_string(),
    )
    .unwrap();
    sb.required_feature_flags = REQUIRED_FEATURE_DELTA_INTEGRITY | REQUIRED_FEATURE_ARRAY_SPLICE;
    assert_eq!(RawSuperblock::decode(&sb.encode()).unwrap(), sb);
    // Any future required bit remains fail-closed until explicitly supported.
    sb.required_feature_flags = 1 << 63;
    assert!(matches!(
        RawSuperblock::decode(&sb.encode()).unwrap_err(),
        ArgosError::IncompatibleFormat(_)
    ));

    sb.required_feature_flags = 0;
    sb.metadata.offset = sb.journal.offset;
    assert!(matches!(
        RawSuperblock::decode(&sb.encode()).unwrap_err(),
        ArgosError::IncompatibleFormat(_)
    ));
}

#[test]
fn superblock_layout_must_fit_the_opened_device() {
    let sb = RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        64 * 1024 * 1024,
        "capos-root".to_string(),
    )
    .unwrap();
    sb.validate_device_capacity(64 * 1024 * 1024).unwrap();
    assert!(matches!(
        sb.validate_device_capacity(32 * 1024 * 1024).unwrap_err(),
        ArgosError::IncompatibleFormat(_)
    ));
}

#[test]
fn superblock_constructor_rejects_unencodable_fields() {
    let create = |disk_id: &str, k: u32, m: u32, chunk_size: u64, label: &str| {
        RawSuperblock::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            disk_id.to_string(),
            0,
            k,
            m,
            chunk_size,
            64 * 1024 * 1024,
            label.to_string(),
        )
    };

    assert!(create("disk-0000", 0, 1, 4096, "pool").is_err());
    assert!(create("disk-0000", 1, 0, 0, "pool").is_err());
    assert!(create(&"d".repeat(64), 1, 0, 4096, "pool").is_err());
    assert!(create("disk-0000", 1, 0, 4096, &"p".repeat(128)).is_err());
}

#[test]
fn label_round_trips_and_rejects_bad_magic() {
    let label = RawDeviceLabel {
        pool_uuid: Uuid::new_v4(),
        device_uuid: Uuid::new_v4(),
        disk_id: "disk-0001".to_string(),
        disk_index: 1,
        generation: 42,
        label: "capos-root".to_string(),
    };
    let mut encoded = label.encode();
    assert_eq!(RawDeviceLabel::decode(&encoded).unwrap(), label);
    encoded[0] = 0;
    assert!(matches!(
        RawDeviceLabel::decode(&encoded).unwrap_err(),
        ArgosError::IncompatibleFormat(_)
    ));
}

fn resign_superblock(bytes: &mut [u8; SUPERBLOCK_SIZE]) {
    let checksum = checksum_with_zeroed_field(bytes, 224, 32);
    bytes[224..256].copy_from_slice(&checksum);
}

fn resign_label(bytes: &mut [u8; DEVICE_LABEL_SIZE]) {
    let checksum = checksum_with_zeroed_field(bytes, 96, 32);
    bytes[96..128].copy_from_slice(&checksum);
}

fn sample_superblock() -> RawSuperblock {
    RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        256 * 1024 * 1024,
        "capos-root".to_string(),
    )
    .unwrap()
}

#[test]
fn constructor_and_large_layout_cover_capacity_and_overflow_edges() {
    let create = |capacity, k, m| {
        RawSuperblock::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "disk".to_string(),
            0,
            k,
            m,
            4096,
            capacity,
            "pool".to_string(),
        )
    };
    assert!(create(MIN_DEVICE_BYTES - 1, 1, 0).is_err());
    assert!(create(64 * 1024 * 1024, u32::MAX, 1).is_err());
    let small = create(64 * 1024 * 1024, 1, 0).unwrap();
    assert_eq!(small.journal.length, JOURNAL_REGION_SIZE);
    assert_eq!(small.metadata.length, METADATA_REGION_SIZE);
    let large = create(LARGE_LAYOUT_MIN_DEVICE_BYTES, 1, 0).unwrap();
    assert_eq!(large.journal.length, LARGE_JOURNAL_REGION_SIZE);
    assert_eq!(large.metadata.length, LARGE_METADATA_REGION_SIZE);
    assert_eq!(large.device_label().disk_id, "disk");
}

#[test]
fn metadata_region_scales_with_device_capacity() {
    let create = |capacity| {
        RawSuperblock::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "disk".to_string(),
            0,
            1,
            0,
            4096,
            capacity,
            "pool".to_string(),
        )
        .unwrap()
    };

    assert_eq!(
        create(LARGE_LAYOUT_MIN_DEVICE_BYTES).metadata.length,
        LARGE_METADATA_REGION_SIZE
    );
    assert_eq!(
        create(32 * 1024 * 1024 * 1024).metadata.length,
        512 * 1024 * 1024
    );
    assert_eq!(
        create(2 * 1024 * 1024 * 1024 * 1024).metadata.length,
        LARGE_METADATA_REGION_MAX_SIZE
    );

    // Real partitions are not always an exact number of MiB.  The scaled
    // region must still stay block aligned so the superblock decodes again.
    let physical = create(31_267_995_136);
    assert!(physical.metadata.length.is_multiple_of(RAW_BLOCK_SIZE));
    assert_eq!(RawSuperblock::decode(&physical.encode()).unwrap(), physical);
}

#[test]
fn previously_formatted_large_devices_keep_their_original_regions() {
    let capacity = 32 * 1024 * 1024 * 1024u64;
    let mut original = RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk".to_string(),
        0,
        1,
        0,
        4096,
        capacity,
        "old-pool".to_string(),
    )
    .unwrap();
    let new_metadata_size = original.metadata.length;
    let old_metadata_size = LARGE_METADATA_REGION_SIZE;
    assert!(new_metadata_size > old_metadata_size);
    let size_difference = new_metadata_size - old_metadata_size;

    // Old superblocks record the 64 MiB region explicitly. Decoding and
    // validating them must never recompute the newer capacity-based layout.
    original.metadata.length = old_metadata_size;
    original.allocator.offset -= size_difference;
    original.data.offset -= size_difference;
    original.data.length += size_difference;
    let decoded = RawSuperblock::decode(&original.encode()).unwrap();
    decoded.validate_device_capacity(capacity).unwrap();
    assert_eq!(decoded, original);
    assert_eq!(decoded.metadata.length, old_metadata_size);
    assert_eq!(decoded.data.offset, original.data.offset);
    assert_eq!(decoded.encode(), original.encode());
}

#[test]
fn superblock_decode_rejects_header_and_geometry_variants() {
    let original = sample_superblock().encode();
    assert!(RawSuperblock::decode(&original[..SUPERBLOCK_SIZE - 1]).is_err());

    let mut bytes = original;
    bytes[..16].fill(0);
    assert!(matches!(
        RawSuperblock::decode(&bytes),
        Err(ArgosError::IncompatibleFormat(_))
    ));

    for mutate in [
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 16, RAW_FORMAT_VERSION + 1),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 20, RAW_FORMAT_VERSION + 1),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 24, 0),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 56, 8192),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 60, 0),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 60, 1000),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 60, 8192),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u32(bytes, 100, 0),
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u64(bytes, 112, 0),
    ] {
        let mut bytes = original;
        mutate(&mut bytes);
        resign_superblock(&mut bytes);
        assert!(RawSuperblock::decode(&bytes).is_err());
    }
}

#[test]
fn superblock_decode_rejects_invalid_regions_and_backup_alignment() {
    let original = sample_superblock().encode();
    for mutate in [
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                128,
                RawRegion {
                    offset: 1,
                    length: 4096,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                128,
                RawRegion {
                    offset: JOURNAL_REGION_OFFSET,
                    length: 0,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                128,
                RawRegion {
                    offset: u64::MAX - 4095,
                    length: 8192,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                144,
                RawRegion {
                    offset: JOURNAL_REGION_OFFSET,
                    length: 4096,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                160,
                RawRegion {
                    offset: METADATA_REGION_OFFSET,
                    length: 4096,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| {
            put_region(
                bytes,
                176,
                RawRegion {
                    offset: ALLOCATOR_REGION_OFFSET,
                    length: 4096,
                },
            )
        },
        |bytes: &mut [u8; SUPERBLOCK_SIZE]| put_u64(bytes, 192, DATA_REGION_OFFSET + 1),
    ] {
        let mut bytes = original;
        mutate(&mut bytes);
        resign_superblock(&mut bytes);
        assert!(RawSuperblock::decode(&bytes).is_err());
    }
}

#[test]
fn capacity_validation_checks_backup_and_each_region_end() {
    let base = sample_superblock();
    let capacity = 256 * 1024 * 1024;
    base.validate_device_capacity(capacity).unwrap();

    let mut bad = base.clone();
    bad.backup_superblock_offset = u64::MAX;
    assert!(bad.validate_device_capacity(capacity).is_err());
    bad = base.clone();
    bad.backup_superblock_offset = capacity;
    assert!(bad.validate_device_capacity(capacity).is_err());
    for region_name in ["journal", "metadata", "allocator", "data"] {
        let mut bad = base.clone();
        let region = match region_name {
            "journal" => &mut bad.journal,
            "metadata" => &mut bad.metadata,
            "allocator" => &mut bad.allocator,
            _ => &mut bad.data,
        };
        region.offset = capacity - 4096;
        region.length = 8192;
        assert!(
            bad.validate_device_capacity(capacity).is_err(),
            "{region_name}"
        );

        let mut overflow = base.clone();
        let region = match region_name {
            "journal" => &mut overflow.journal,
            "metadata" => &mut overflow.metadata,
            "allocator" => &mut overflow.allocator,
            _ => &mut overflow.data,
        };
        region.offset = u64::MAX - 4095;
        region.length = 8192;
        assert!(
            overflow.validate_device_capacity(capacity).is_err(),
            "{region_name}"
        );
    }
}

#[test]
fn device_label_decode_rejects_size_version_endian_checksum_and_utf8() {
    let label = sample_superblock().device_label();
    let original = label.encode();
    assert!(RawDeviceLabel::decode(&original[..DEVICE_LABEL_SIZE - 1]).is_err());

    for mutate in [
        |bytes: &mut [u8; DEVICE_LABEL_SIZE]| put_u32(bytes, 16, RAW_FORMAT_VERSION + 1),
        |bytes: &mut [u8; DEVICE_LABEL_SIZE]| put_u32(bytes, 20, 0),
    ] {
        let mut bytes = original;
        mutate(&mut bytes);
        resign_label(&mut bytes);
        assert!(RawDeviceLabel::decode(&bytes).is_err());
    }
    let mut checksum = original;
    checksum[400] ^= 1;
    assert!(matches!(
        RawDeviceLabel::decode(&checksum),
        Err(ArgosError::Checksum(_))
    ));

    let mut invalid_utf8 = original;
    invalid_utf8[128] = 0xff;
    invalid_utf8[129] = 0;
    resign_label(&mut invalid_utf8);
    assert!(matches!(
        RawDeviceLabel::decode(&invalid_utf8),
        Err(ArgosError::CorruptedMetadata(_))
    ));
}

#[test]
fn alignment_and_binary_field_helpers_cover_zero_short_and_saturation() {
    assert_eq!(align_up(7, 0), 7);
    assert_eq!(align_up(7, 4), 8);
    assert_eq!(align_up(u64::MAX, 4096), u64::MAX);
    assert_eq!(align_down(7, 0), 7);
    assert_eq!(align_down(7, 4), 4);

    assert!(get_u32(&[0; 3], 0).is_err());
    assert!(get_u64(&[0; 7], 0).is_err());
    assert!(uuid_from(&[0; 15], 0).is_err());
    assert!(get_fixed_str(&[0; 3], 0, 4).is_err());
    assert_eq!(get_fixed_str(b"abc\0tail", 0, 8).unwrap(), "abc");
    assert!(get_fixed_str(&[0xff, 0], 0, 2).is_err());

    let mut fixed = [0u8; 5];
    put_fixed_str(&mut fixed, 0, 5, "too-long-value");
    assert_eq!(&fixed, b"too-\0");
}

#[test]
fn codec_id_is_optional_for_legacy_and_rejects_unknown_codecs() {
    let new = sample_superblock();
    assert_eq!(new.codec_id(), CODEC_ID_VANDERMONDE_GF8);
    assert_eq!(RawSuperblock::decode(&new.encode()).unwrap().codec_id(), 1);

    // The old (pre-#259) superblock has no codec ID. Re-encoding it does
    // not rewrite any reserved bits or force a migration.
    let mut legacy = new.clone();
    legacy.feature_flags &= !CODEC_ID_MASK;
    let encoded = legacy.encode();
    let reopened = RawSuperblock::decode(&encoded).unwrap();
    assert_eq!(reopened.codec_id(), CODEC_ID_LEGACY_GF8);
    assert_eq!(reopened.encode(), encoded);

    // Future incompatible codes must be rejected, not silently decoded
    // using a different generator matrix.
    let mut unknown = legacy.clone();
    unknown.feature_flags |= 2u64 << CODEC_ID_SHIFT;
    assert!(matches!(
        RawSuperblock::decode(&unknown.encode()),
        Err(ArgosError::IncompatibleFormat(_))
    ));
}

#[test]
fn codec_identifier_does_not_change_existing_superblock_geometry() {
    let new = sample_superblock();
    let mut old = new.clone();
    old.feature_flags = 0;
    let mut old_bytes = old.encode();
    let new_bytes = new.encode();
    assert_eq!(old_bytes.len(), new_bytes.len());
    // The optional feature bits and their checksum are the only changes.
    old_bytes[40..48].copy_from_slice(&new_bytes[40..48]);
    old_bytes[224..256].copy_from_slice(&new_bytes[224..256]);
    assert_eq!(old_bytes, new_bytes);
}

#[test]
fn paged_layout_at_the_large_boundary_leaves_room_for_a_staging_arena() {
    let capacity = LARGE_LAYOUT_MIN_DEVICE_BYTES;
    let create = |paged| {
        RawSuperblock::new_with_layout(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "disk-0000".to_string(),
            0,
            2,
            1,
            262_144,
            capacity,
            "pool".to_string(),
            paged,
        )
        .unwrap()
    };
    let paged = create(true);
    assert_eq!(
        paged.metadata.length,
        align_down(capacity / 12, RAW_BLOCK_SIZE)
    );
    assert!(paged.metadata.length < LARGE_METADATA_REGION_SIZE);
    // Reconfiguration reserves a second arena from the data tail, so the
    // data region must remain larger than one arena even before any writes.
    assert!(paged.data.length >= 2 * paged.metadata.length);
    // The legacy checkpoint layout keeps its historical 64 MiB floor.
    assert_eq!(create(false).metadata.length, LARGE_METADATA_REGION_SIZE);
}

#[test]
fn paged_layout_reserves_metadata_for_record_pages() {
    let capacity = 32 * 1024 * 1024 * 1024u64;
    let legacy = RawSuperblock::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        4,
        4,
        262_144,
        capacity,
        "pool".to_string(),
    )
    .unwrap();
    let paged = RawSuperblock::new_with_layout(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        4,
        4,
        262_144,
        capacity,
        "pool".to_string(),
        true,
    )
    .unwrap();
    assert_eq!(legacy.metadata.length, capacity / 64);
    assert_eq!(paged.metadata.length, (capacity / 12) & !4095);
    assert!(paged.data.length < legacy.data.length);
    // Very large members keep the reserve bounded.
    let huge = RawSuperblock::new_with_layout(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        4,
        4,
        262_144,
        1024 * 1024 * 1024 * 1024,
        "pool".to_string(),
        true,
    )
    .unwrap();
    assert_eq!(huge.metadata.length, 4 * 1024 * 1024 * 1024);
}

#[test]
fn explicit_paged_arena_size_overrides_the_capacity_default() {
    let capacity = 32 * 1024 * 1024 * 1024u64;
    let explicit = 6 * 1024 * 1024 * 1024u64;
    let sb = RawSuperblock::new_with_layout_and_metadata(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        4,
        4,
        262_144,
        capacity,
        "pool".to_string(),
        true,
        Some(explicit),
    )
    .unwrap();
    assert_eq!(sb.metadata.length, explicit);
    assert_eq!(sb.data.offset, sb.allocator.offset + sb.allocator.length);
    // The encoded superblock must decode with the same custom geometry.
    assert_eq!(RawSuperblock::decode(&sb.encode()).unwrap(), sb);
    assert!(sb.data.length > 20 * 1024 * 1024 * 1024);

    // Small (<128 MiB) layouts also honor an explicit region by moving the
    // allocator and data regions after it; the default stays byte-identical.
    let small_default = RawSuperblock::new_with_layout(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        64 * 1024 * 1024,
        "small".to_string(),
        true,
    )
    .unwrap();
    assert_eq!(small_default.metadata.length, METADATA_REGION_SIZE);
    assert_eq!(small_default.data.offset, DATA_REGION_OFFSET);
    let small_explicit = RawSuperblock::new_with_layout_and_metadata(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "disk-0000".to_string(),
        0,
        2,
        1,
        262_144,
        64 * 1024 * 1024,
        "small".to_string(),
        true,
        Some(2 * 1024 * 1024),
    )
    .unwrap();
    assert_eq!(small_explicit.metadata.length, 2 * 1024 * 1024);
    assert_eq!(small_explicit.metadata.offset, METADATA_REGION_OFFSET);
    assert_eq!(small_explicit.data.offset, 10 * 1024 * 1024);
    assert_eq!(
        RawSuperblock::decode(&small_explicit.encode()).unwrap(),
        small_explicit
    );
}

#[test]
fn explicit_paged_arena_size_rejects_invalid_geometry() {
    let build = |capacity: u64, bytes: u64| {
        RawSuperblock::new_with_layout_and_metadata(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "disk-0000".to_string(),
            0,
            1,
            1,
            262_144,
            capacity,
            "pool".to_string(),
            true,
            Some(bytes),
        )
    };
    assert!(build(64 * 1024 * 1024, 4097).is_err());
    assert!(build(64 * 1024 * 1024, 4096).is_err());
    assert!(build(64 * 1024 * 1024, 64 * 1024).is_ok());
    // The reserve must still leave a usable data region.
    assert!(build(64 * 1024 * 1024, 64 * 1024 * 1024).is_err());
}
