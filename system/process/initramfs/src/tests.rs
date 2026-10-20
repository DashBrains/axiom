use super::*;

fn sample() -> Vec<u8> {
    build(&[("sh", b"shell bytes"), ("cat", b"c"), ("empty", b"")]).unwrap()
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn entry_at(index: usize) -> usize {
    HEADER_SIZE + index * ENTRY_SIZE
}

#[test]
fn build_and_parse_round_trip_in_name_order() {
    let bytes = sample();
    let archive = Archive::parse(&bytes).unwrap();
    assert_eq!(archive.len(), 3);
    let entries: Vec<_> = archive.entries().collect();
    assert_eq!(
        entries,
        [
            Entry {
                name: "cat",
                data: b"c"
            },
            Entry {
                name: "empty",
                data: b""
            },
            Entry {
                name: "sh",
                data: b"shell bytes"
            },
        ]
    );
    assert_eq!(archive.get("sh"), Some(&b"shell bytes"[..]));
    assert_eq!(archive.get("missing"), None);
    assert_eq!(bytes.len() % ALIGN, 0);
    for entry in &entries {
        let offset = entry.data.as_ptr() as usize - bytes.as_ptr() as usize;
        assert_eq!(offset % ALIGN, 0, "{} is aligned", entry.name);
    }
}

#[test]
fn builds_are_deterministic_regardless_of_input_order() {
    let a = build(&[("b", b"2"), ("a", b"1")]).unwrap();
    let b = build(&[("a", b"1"), ("b", b"2")]).unwrap();
    assert_eq!(a, b);
    let empty = build(&[]).unwrap();
    assert_eq!(empty.len(), HEADER_SIZE);
    assert!(Archive::parse(&empty).unwrap().is_empty());
}

#[test]
fn build_rejects_bad_input() {
    assert_eq!(
        build(&[("a", b"1"), ("a", b"2")]),
        Err(ArchiveError::NamesNotSorted)
    );
    for name in ["", ".", "..", "Upper", "a/b", "with space", &"n".repeat(33)] {
        assert_eq!(
            build(&[(name, b"x")]),
            Err(ArchiveError::BadName),
            "{name:?}"
        );
    }
    let big = vec![0u8; MAX_FILE_BYTES + 1];
    assert_eq!(build(&[("big", &big)]), Err(ArchiveError::FileTooLarge));
    let many: Vec<(String, Vec<u8>)> = (0..=MAX_ENTRIES)
        .map(|i| (format!("f{i:02}"), vec![]))
        .collect();
    let refs: Vec<(&str, &[u8])> = many
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    assert_eq!(build(&refs), Err(ArchiveError::TooManyEntries));
    let exact = vec![1u8; MAX_FILE_BYTES];
    assert!(Archive::parse(&build(&[("max", &exact)]).unwrap()).is_ok());
}

#[test]
fn header_corruption_is_rejected() {
    let good = sample();
    assert_eq!(
        Archive::parse(&good[..15]).err(),
        Some(ArchiveError::TruncatedHeader)
    );
    let mut magic = good.clone();
    magic[0] = b'X';
    assert_eq!(Archive::parse(&magic).err(), Some(ArchiveError::BadMagic));
    let mut version = good.clone();
    version[8] = 2;
    assert_eq!(
        Archive::parse(&version).err(),
        Some(ArchiveError::BadVersion)
    );
    let mut reserved = good.clone();
    reserved[13] = 1;
    assert_eq!(
        Archive::parse(&reserved).err(),
        Some(ArchiveError::BadReserved)
    );
    let mut count = good.clone();
    count[10] = u8::try_from(MAX_ENTRIES + 1).unwrap();
    assert_eq!(
        Archive::parse(&count).err(),
        Some(ArchiveError::TooManyEntries)
    );
    let mut huge_count = good.clone();
    huge_count[10] = 0xff;
    huge_count[11] = 0xff;
    assert_eq!(
        Archive::parse(&huge_count).err(),
        Some(ArchiveError::TooManyEntries)
    );
    // A count claiming more entries than the table holds.
    let mut short = build(&[("a", b"")]).unwrap();
    short[10] = 30;
    assert_eq!(
        Archive::parse(&short).err(),
        Some(ArchiveError::TableOutOfBounds)
    );
}

#[test]
fn entry_corruption_is_rejected() {
    let good = sample();
    let first = entry_at(0);
    let mut name = good.clone();
    name[first] = b'C';
    assert_eq!(Archive::parse(&name).err(), Some(ArchiveError::BadName));
    let mut padding = good.clone();
    padding[first + 20] = b'x'; // after the NUL that ends "cat"
    assert_eq!(Archive::parse(&padding).err(), Some(ArchiveError::BadName));
    let mut utf8 = good.clone();
    utf8[first] = 0xff;
    assert_eq!(Archive::parse(&utf8).err(), Some(ArchiveError::BadName));
    let mut empty_name = good.clone();
    empty_name[first..first + NAME_SIZE].fill(0);
    assert_eq!(
        Archive::parse(&empty_name).err(),
        Some(ArchiveError::BadName)
    );
    let mut order = good.clone();
    order[first..first + 3].copy_from_slice(b"zzz");
    assert_eq!(
        Archive::parse(&order).err(),
        Some(ArchiveError::NamesNotSorted)
    );
    let mut duplicate = good.clone();
    let second = entry_at(1);
    duplicate.copy_within(first..first + NAME_SIZE, second);
    assert_eq!(
        Archive::parse(&duplicate).err(),
        Some(ArchiveError::NamesNotSorted)
    );
    let mut reserved = good.clone();
    reserved[first + 47] = 1;
    assert_eq!(
        Archive::parse(&reserved).err(),
        Some(ArchiveError::BadReserved)
    );
}

#[test]
fn offsets_and_lengths_must_be_canonical_and_in_bounds() {
    let good = sample();
    let first = entry_at(0);
    let offset = u32::from_le_bytes(good[first + 32..first + 36].try_into().unwrap());
    let mut shifted = good.clone();
    put_u32(&mut shifted, first + 32, offset + 16);
    assert_eq!(
        Archive::parse(&shifted).err(),
        Some(ArchiveError::BadOffset)
    );
    let mut overlap = good.clone();
    put_u32(&mut overlap, first + 32, 0);
    assert_eq!(
        Archive::parse(&overlap).err(),
        Some(ArchiveError::BadOffset)
    );
    let mut huge = good.clone();
    put_u32(&mut huge, first + 36, u32::MAX);
    assert_eq!(
        Archive::parse(&huge).err(),
        Some(ArchiveError::FileTooLarge)
    );
    // The last file claims more bytes than remain.
    let last = entry_at(2);
    let mut long = good.clone();
    put_u32(&mut long, last + 36, 4096);
    assert_eq!(
        Archive::parse(&long).err(),
        Some(ArchiveError::DataOutOfBounds)
    );
    // Growing an earlier file moves every later offset off its canonical
    // position.
    let mut grown = good.clone();
    put_u32(&mut grown, first + 36, 17);
    assert_eq!(Archive::parse(&grown).err(), Some(ArchiveError::BadOffset));
}

#[test]
fn padding_truncation_and_trailing_bytes_are_rejected() {
    let good = sample();
    let mut padding = good.clone();
    let cat = Archive::parse(&good).unwrap().get("cat").unwrap();
    let after_cat = cat.as_ptr() as usize - good.as_ptr() as usize + cat.len();
    padding[after_cat] = 1;
    assert_eq!(
        Archive::parse(&padding).err(),
        Some(ArchiveError::BadPadding)
    );
    let mut trailing = good.clone();
    trailing.extend_from_slice(&[0; 16]);
    assert_eq!(
        Archive::parse(&trailing).err(),
        Some(ArchiveError::TrailingBytes)
    );
    let mut odd = good.clone();
    odd.push(0);
    assert_eq!(
        Archive::parse(&odd).err(),
        Some(ArchiveError::TrailingBytes)
    );
    for cut in [1, 5, 16] {
        let truncated = &good[..good.len() - cut];
        assert!(Archive::parse(truncated).is_err(), "cut {cut}");
    }
    let mut final_padding = good.clone();
    let last = final_padding.len() - 1;
    final_padding[last] = 7;
    assert_eq!(
        Archive::parse(&final_padding).err(),
        Some(ArchiveError::BadPadding)
    );
}

#[test]
fn every_single_byte_corruption_is_either_rejected_or_harmless() {
    // Flip each byte of a small archive: parsing must never panic, and a
    // parse that succeeds must still describe in-bounds files.
    let good = sample();
    for index in 0..good.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut bytes = good.clone();
            bytes[index] ^= flip;
            if let Ok(archive) = Archive::parse(&bytes) {
                for entry in archive.entries() {
                    assert!(is_valid_name(entry.name));
                }
                assert_eq!(archive.entries().count(), archive.len());
            }
        }
    }
}

#[test]
fn errors_describe_themselves() {
    let error: &dyn core::error::Error = &ArchiveError::TrailingBytes;
    assert_eq!(error.to_string(), "bytes follow the last file");
}
