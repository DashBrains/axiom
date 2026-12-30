use mkext4::{BlockSize, empty};

#[test]
fn journal_header_and_backup_agree_with_the_inode() {
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        let image = empty(size);
        let bytes = image.bytes();
        let bs = usize::from(size.bytes());
        let sb = &bytes[1024..2048];
        assert_eq!(bytes.len(), 2048 * bs);
        assert_eq!(u32::from_le_bytes(sb[0xe0..0xe4].try_into().unwrap()), 8);
        assert_eq!(sb[0xfd], 1);
        let table_block = if bs == 1024 { 5 } else { 4 };
        let offset = table_block * bs + 7 * 256;
        let inode = &bytes[offset..offset + 256];
        assert_eq!(&sb[0x10c..0x148], &inode[0x28..0x64]);
        assert_eq!(&sb[0x148..0x14c], &inode[0x6c..0x70]);
        assert_eq!(&sb[0x14c..0x150], &inode[0x04..0x08]);
        assert_eq!(
            u32::from_le_bytes(inode[4..8].try_into().unwrap()),
            1024 * u32::from(size.bytes())
        );
        assert_eq!(
            u16::from_le_bytes(inode[0x38..0x3a].try_into().unwrap()),
            1024
        );
        let first = u32::from_le_bytes(inode[0x3c..0x40].try_into().unwrap()) as usize;
        let journal = &bytes[first * bs..(first + 1024) * bs];
        for (offset, value) in [
            (0, 0xc03b_3998),
            (4, 4),
            (0x0c, u32::from(size.bytes())),
            (0x10, 1024),
            (0x14, 1),
            (0x18, 1),
            (0x1c, 0),
            (0x24, 0),
            (0x28, 0),
            (0x2c, 0),
            (0x40, 1),
        ] {
            assert_eq!(
                u32::from_be_bytes(journal[offset..offset + 4].try_into().unwrap()),
                value
            );
        }
        assert_eq!(&journal[0x30..0x40], &sb[0x68..0x78]);
        assert!(journal[0x44..].iter().all(|&byte| byte == 0));
    }
}

#[test]
fn generating_the_same_size_twice_yields_the_same_image() {
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        let first = empty(size);
        let second = empty(size);
        assert_eq!(first.bytes(), second.bytes());
        assert_eq!(first.manifest().to_string(), second.manifest().to_string());
    }
}
