use abi::AxiomError;

use super::*;

const LIMITS: Limits = Limits {
    nodes: 16,
    data_bytes: 8 * BLOCK_SIZE as u64,
    file_size: 5 * BLOCK_SIZE as u64,
    entries_per_directory: 6,
};

fn fs() -> RamFs {
    RamFs::new(LIMITS).unwrap()
}

fn checked(fs: &RamFs) {
    fs.check().unwrap();
}

fn create(fs: &mut RamFs, path: &str) -> OpenFile {
    let options = OpenOptions {
        create: true,
        ..OpenOptions::default()
    };
    let root = fs.root();
    let (node, kind) = open(fs, Location::new(root, path.as_bytes()), options).unwrap();
    assert_eq!(kind, NodeKind::File);
    OpenFile::new(node, OpenOptions::default())
}

fn open_path(
    fs: &mut RamFs,
    path: &str,
    options: OpenOptions,
) -> Result<(NodeId, NodeKind), AxiomError> {
    let root = fs.root();
    open(fs, Location::new(root, path.as_bytes()), options)
}

fn names(fs: &RamFs, dir: NodeId) -> Vec<(String, NodeKind)> {
    let mut out = Vec::new();
    let mut name = [0u8; path::MAX_NAME];
    for index in 0.. {
        match fs.readdir(Position::new(dir, index), &mut name).unwrap() {
            Some((kind, len)) => out.push((String::from_utf8(name[..len].to_vec()).unwrap(), kind)),
            None => break,
        }
    }
    out
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| i.to_le_bytes()[0].wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn read_all(fs: &RamFs, node: NodeId) -> Vec<u8> {
    let size = usize::try_from(fs.stat(node).unwrap().size).unwrap();
    let mut buffer = vec![0xaa; size + 7];
    assert_eq!(fs.read(Position::new(node, 0), &mut buffer).unwrap(), size);
    buffer.truncate(size);
    buffer
}

#[test]
fn a_new_file_system_has_only_the_root() {
    let fs = fs();
    let usage = fs.usage();
    assert_eq!((usage.nodes, usage.directories, usage.files), (1, 1, 0));
    assert_eq!(
        fs.stat(fs.root()),
        Ok(Stat {
            kind: NodeKind::Directory,
            size: 0
        })
    );
    checked(&fs);
    assert_eq!(
        RamFs::new(Limits { nodes: 0, ..LIMITS }).err(),
        Some(AxiomError::InvalidArgument)
    );
}

#[test]
fn directories_and_files_are_created_and_listed_in_name_order() {
    let mut fs = fs();
    let root = fs.root();
    mkdir(&mut fs, root, b"docs").unwrap();
    mkdir(&mut fs, root, b"/docs/sub/").unwrap();
    create(&mut fs, "docs/b.txt");
    create(&mut fs, "docs/a.txt");
    let (docs, kind) = open_path(&mut fs, "docs", OpenOptions::default()).unwrap();
    assert_eq!(kind, NodeKind::Directory);
    assert_eq!(
        names(&fs, docs),
        [
            ("a.txt".into(), NodeKind::File),
            ("b.txt".into(), NodeKind::File),
            ("sub".into(), NodeKind::Directory)
        ]
    );
    assert_eq!(fs.stat(docs).unwrap().size, 3);
    assert_eq!(
        mkdir(&mut fs, root, b"docs"),
        Err(AxiomError::AlreadyExists)
    );
    assert_eq!(
        mkdir(&mut fs, root, b"missing/x"),
        Err(AxiomError::NotFound)
    );
    assert_eq!(mkdir(&mut fs, root, b"/"), Err(AxiomError::InvalidPath));
    checked(&fs);
}

#[test]
fn writes_across_block_boundaries_read_back_identically() {
    let mut fs = fs();
    let mut file = create(&mut fs, "data");
    let data = pattern(3 * BLOCK_SIZE + 123, 7);
    // Uneven chunks, so writes straddle block boundaries.
    for chunk in data.chunks(1000) {
        assert_eq!(file.write(&mut fs, chunk), Ok(chunk.len()));
    }
    assert_eq!(read_all(&fs, file.node()), data);
    assert_eq!(fs.usage().data_bytes, 4 * BLOCK_SIZE as u64);
    // Reads straddling a boundary, and at and past the end.
    let mut small = [0u8; 12];
    assert_eq!(
        fs.read(
            Position::new(file.node(), BLOCK_SIZE as u64 - 6),
            &mut small
        ),
        Ok(12)
    );
    assert_eq!(small[..], data[BLOCK_SIZE - 6..BLOCK_SIZE + 6]);
    assert_eq!(
        fs.read(
            Position::new(file.node(), data.len() as u64 - 2),
            &mut small
        ),
        Ok(2)
    );
    assert_eq!(
        fs.read(Position::new(file.node(), data.len() as u64), &mut small),
        Ok(0)
    );
    assert_eq!(
        fs.read(Position::new(file.node(), u64::MAX), &mut small),
        Ok(0)
    );
    checked(&fs);
}

#[test]
fn holes_read_as_zero_and_use_no_blocks() {
    let mut fs = fs();
    let file = create(&mut fs, "sparse");
    let offset = 3 * BLOCK_SIZE as u64 + 10;
    assert_eq!(fs.write(Position::new(file.node(), offset), b"end"), Ok(3));
    assert_eq!(fs.usage().data_bytes, BLOCK_SIZE as u64);
    let contents = read_all(&fs, file.node());
    let (hole, tail) = contents.split_at(usize::try_from(offset).unwrap());
    assert_eq!(contents.len() as u64, offset + 3);
    assert!(hole.iter().all(|&b| b == 0));
    assert_eq!(tail, b"end");
    checked(&fs);
}

#[test]
fn truncate_shrinks_extends_and_zeroes() {
    let mut fs = fs();
    let file = create(&mut fs, "t");
    let data = pattern(2 * BLOCK_SIZE + 50, 1);
    fs.write(Position::new(file.node(), 0), &data).unwrap();
    fs.truncate(file.node(), 100).unwrap();
    assert_eq!(fs.usage().data_bytes, BLOCK_SIZE as u64);
    assert_eq!(read_all(&fs, file.node()), data[..100]);
    checked(&fs);
    // Extending exposes zeros, never the old bytes.
    fs.truncate(file.node(), 3000).unwrap();
    let contents = read_all(&fs, file.node());
    assert_eq!(contents[..100], data[..100]);
    assert!(contents[100..].iter().all(|&b| b == 0));
    fs.truncate(file.node(), 0).unwrap();
    assert_eq!(fs.usage().data_bytes, 0);
    assert_eq!(
        fs.truncate(file.node(), LIMITS.file_size + 1),
        Err(AxiomError::NoSpace)
    );
    checked(&fs);
}

#[test]
fn open_file_descriptions_seek_and_append() {
    let mut fs = fs();
    let mut file = create(&mut fs, "f");
    file.write(&mut fs, b"hello world").unwrap();
    assert_eq!(file.offset(), 11);
    assert_eq!(
        file.seek(
            &fs,
            Seek {
                whence: Whence::Set,
                delta: 6
            }
        ),
        Ok(6)
    );
    let mut word = [0u8; 5];
    assert_eq!(file.read(&fs, &mut word), Ok(5));
    assert_eq!(&word, b"world");
    assert_eq!(
        file.seek(
            &fs,
            Seek {
                whence: Whence::Current,
                delta: -5
            }
        ),
        Ok(6)
    );
    assert_eq!(
        file.seek(
            &fs,
            Seek {
                whence: Whence::End,
                delta: -1
            }
        ),
        Ok(10)
    );
    assert_eq!(
        file.seek(
            &fs,
            Seek {
                whence: Whence::Current,
                delta: -11
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(Whence::try_from(SEEK_SET), Ok(Whence::Set));
    assert_eq!(Whence::try_from(SEEK_CURRENT), Ok(Whence::Current));
    assert_eq!(Whence::try_from(SEEK_END), Ok(Whence::End));
    assert_eq!(Whence::try_from(3), Err(AxiomError::InvalidArgument));
    assert_eq!(file.offset(), 10, "a failed seek leaves the offset");
    // Seeking past the end is allowed; a read there returns 0.
    assert_eq!(
        file.seek(
            &fs,
            Seek {
                whence: Whence::End,
                delta: 100
            }
        ),
        Ok(111)
    );
    assert_eq!(file.read(&fs, &mut word), Ok(0));

    let mut appender = OpenFile::new(
        file.node(),
        OpenOptions {
            append: true,
            ..OpenOptions::default()
        },
    );
    appender
        .seek(
            &fs,
            Seek {
                whence: Whence::Set,
                delta: 0,
            },
        )
        .unwrap();
    appender.write(&mut fs, b"!").unwrap();
    assert_eq!(appender.offset(), 12);
    assert_eq!(read_all(&fs, file.node()), b"hello world!");
    checked(&fs);
}

#[test]
fn open_options_and_type_mismatches() {
    let mut fs = fs();
    let root = fs.root();
    mkdir(&mut fs, root, b"dir").unwrap();
    let file = create(&mut fs, "dir/file");
    fs.close(file.node());
    let plain = OpenOptions::default();
    let exclusive = OpenOptions {
        create: true,
        exclusive: true,
        ..plain
    };
    assert_eq!(
        open_path(&mut fs, "missing", plain),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        open_path(&mut fs, "dir/file", exclusive),
        Err(AxiomError::AlreadyExists)
    );
    assert_eq!(
        open_path(
            &mut fs,
            "dir/file",
            OpenOptions {
                directory: true,
                ..plain
            }
        ),
        Err(AxiomError::NotDirectory)
    );
    assert_eq!(
        open_path(&mut fs, "dir/file/x", plain),
        Err(AxiomError::NotDirectory)
    );
    for options in [
        OpenOptions {
            truncate: true,
            ..plain
        },
        OpenOptions {
            append: true,
            ..plain
        },
        OpenOptions {
            create: true,
            ..plain
        },
    ] {
        assert_eq!(
            open_path(&mut fs, "dir", options),
            Err(AxiomError::IsDirectory)
        );
    }
    assert_eq!(
        open_path(
            &mut fs,
            "x",
            OpenOptions {
                exclusive: true,
                ..plain
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        open_path(
            &mut fs,
            "x",
            OpenOptions {
                create: true,
                directory: true,
                ..plain
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        open_path(&mut fs, "..", plain),
        Err(AxiomError::InvalidPath)
    );
    assert_eq!(fs.usage().pins, 0, "failed opens pin nothing");
    // The base itself opens as a directory.
    assert_eq!(
        open_path(&mut fs, "", plain).map(|(_, kind)| kind),
        Ok(NodeKind::Directory)
    );
    // Directory-only operations on files, and the reverse.
    assert_eq!(
        fs.read(Position::new(root, 0), &mut [0; 4]),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(
        fs.write(Position::new(root, 0), b"x"),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(fs.truncate(root, 0), Err(AxiomError::IsDirectory));
    assert_eq!(
        fs.readdir(Position::new(file.node(), 0), &mut [0; 8]),
        Err(AxiomError::NotDirectory)
    );
    assert_eq!(unlink(&mut fs, root, b"dir"), Err(AxiomError::IsDirectory));
    assert_eq!(
        rmdir(&mut fs, root, b"dir/file"),
        Err(AxiomError::NotDirectory)
    );
    assert_eq!(rmdir(&mut fs, root, b"dir"), Err(AxiomError::NotEmpty));
    checked(&fs);
}

#[test]
fn open_with_truncate_empties_the_file() {
    let mut fs = fs();
    let file = create(&mut fs, "f");
    fs.write(Position::new(file.node(), 0), b"contents")
        .unwrap();
    let (node, _) = open_path(
        &mut fs,
        "f",
        OpenOptions {
            truncate: true,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_eq!(node, file.node());
    assert_eq!(fs.stat(node).unwrap().size, 0);
    assert_eq!(fs.usage().pins, 2);
}

#[test]
fn unlinked_files_live_until_the_last_close() {
    let mut fs = fs();
    let root = fs.root();
    let mut file = create(&mut fs, "doomed");
    file.write(&mut fs, b"still here").unwrap();
    fs.open(file.node()).unwrap(); // a second description
    unlink(&mut fs, root, b"doomed").unwrap();
    assert_eq!(
        open_path(&mut fs, "doomed", OpenOptions::default()),
        Err(AxiomError::NotFound)
    );
    assert_eq!(read_all(&fs, file.node()), b"still here");
    assert_eq!(fs.usage().nodes, 2);
    checked(&fs);
    fs.close(file.node());
    assert_eq!(fs.usage().nodes, 2);
    fs.close(file.node());
    assert_eq!(
        fs.usage(),
        Usage {
            nodes: 1,
            directories: 1,
            ..Usage::default()
        }
    );
    assert_eq!(
        fs.stat(file.node()),
        Err(AxiomError::NotFound),
        "the id is stale"
    );
    checked(&fs);
}

#[test]
fn a_removed_directory_that_is_open_accepts_no_entries() {
    let mut fs = fs();
    let root = fs.root();
    mkdir(&mut fs, root, b"gone").unwrap();
    let (dir, _) = open_path(&mut fs, "gone", OpenOptions::default()).unwrap();
    rmdir(&mut fs, root, b"gone").unwrap();
    assert_eq!(fs.create(dir, "x"), Err(AxiomError::NotFound));
    assert_eq!(fs.readdir(Position::new(dir, 0), &mut [0; 8]), Ok(None));
    fs.close(dir);
    assert_eq!(fs.usage().nodes, 1);
    checked(&fs);
}

#[test]
fn rename_moves_replaces_and_refuses_cycles() {
    let mut fs = fs();
    let root = fs.root();
    mkdir(&mut fs, root, b"a").unwrap();
    mkdir(&mut fs, root, b"a/b").unwrap();
    let one = create(&mut fs, "a/one");
    fs.write(Position::new(one.node(), 0), b"1").unwrap();
    fs.close(one.node());
    let two = create(&mut fs, "two");
    fs.write(Position::new(two.node(), 0), b"22").unwrap();
    fs.close(two.node());

    rename(
        &mut fs,
        Rename {
            base: root,
            from: b"a/one",
            to: b"a/b/moved",
        },
    )
    .unwrap();
    assert_eq!(
        open_path(&mut fs, "a/one", OpenOptions::default()),
        Err(AxiomError::NotFound)
    );
    let (moved, _) = open_path(&mut fs, "a/b/moved", OpenOptions::default()).unwrap();
    assert_eq!(read_all(&fs, moved), b"1");
    fs.close(moved);

    // A file replaces a file; the replaced one is freed.
    let before = fs.usage().nodes;
    rename(
        &mut fs,
        Rename {
            base: root,
            from: b"two",
            to: b"a/b/moved",
        },
    )
    .unwrap();
    let (moved, _) = open_path(&mut fs, "a/b/moved", OpenOptions::default()).unwrap();
    assert_eq!(read_all(&fs, moved), b"22");
    fs.close(moved);
    assert_eq!(fs.usage().nodes, before - 1);

    // Directories move, but never beneath themselves.
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"a",
                to: b"a/b/c"
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"a",
                to: b"a/x"
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    mkdir(&mut fs, root, b"z").unwrap();
    rename(
        &mut fs,
        Rename {
            base: root,
            from: b"a/b",
            to: b"z/b",
        },
    )
    .unwrap();
    let (z, _) = open_path(&mut fs, "z", OpenOptions::default()).unwrap();
    assert_eq!(names(&fs, z), [("b".into(), NodeKind::Directory)]);
    fs.close(z);
    checked(&fs);

    // Type conflicts, missing sources, same name.
    let file = create(&mut fs, "f");
    fs.close(file.node());
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"f",
                to: b"z"
            }
        ),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"z",
                to: b"f"
            }
        ),
        Err(AxiomError::AlreadyExists)
    );
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"nope",
                to: b"f2"
            }
        ),
        Err(AxiomError::NotFound)
    );
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"f",
                to: b"f"
            }
        ),
        Ok(())
    );
    assert_eq!(
        rename(
            &mut fs,
            Rename {
                base: root,
                from: b"f",
                to: b"/"
            }
        ),
        Err(AxiomError::InvalidPath)
    );
    checked(&fs);
}

#[test]
fn an_open_replaced_file_survives_until_closed() {
    let mut fs = fs();
    let root = fs.root();
    let old = create(&mut fs, "target");
    fs.write(Position::new(old.node(), 0), b"old").unwrap();
    let new = create(&mut fs, "temp");
    fs.write(Position::new(new.node(), 0), b"new").unwrap();
    fs.close(new.node());
    rename(
        &mut fs,
        Rename {
            base: root,
            from: b"temp",
            to: b"target",
        },
    )
    .unwrap();
    assert_eq!(read_all(&fs, old.node()), b"old");
    checked(&fs);
    fs.close(old.node());
    assert_eq!(fs.usage().files, 1);
    checked(&fs);
}

#[test]
fn node_and_entry_limits_fail_cleanly() {
    let mut fs = fs();
    let root = fs.root();
    for index in 0..LIMITS.entries_per_directory {
        mkdir(&mut fs, root, format!("d{index}").as_bytes()).unwrap();
    }
    assert_eq!(mkdir(&mut fs, root, b"one-more"), Err(AxiomError::NoSpace));
    // Fill the node table through subdirectories.
    let mut created = 1 + LIMITS.entries_per_directory;
    'fill: for dir in 0..LIMITS.entries_per_directory {
        for index in 0..LIMITS.entries_per_directory {
            if created == LIMITS.nodes {
                break 'fill;
            }
            mkdir(&mut fs, root, format!("d{dir}/n{index}").as_bytes()).unwrap();
            created += 1;
        }
    }
    let before = fs.usage();
    assert_eq!(mkdir(&mut fs, root, b"d5/last"), Err(AxiomError::NoSpace));
    assert_eq!(
        open_path(
            &mut fs,
            "d5/file",
            OpenOptions {
                create: true,
                ..OpenOptions::default()
            }
        ),
        Err(AxiomError::NoSpace)
    );
    assert_eq!(fs.usage(), before);
    checked(&fs);
    // Freeing a node makes room again.
    rmdir(&mut fs, root, b"d0/n0").unwrap();
    mkdir(&mut fs, root, b"d5/last").unwrap();
    checked(&fs);
}

#[test]
fn data_and_file_size_limits_fail_without_partial_writes() {
    let mut fs = fs();
    let first = create(&mut fs, "first");
    let second = create(&mut fs, "second");
    let full = pattern(5 * BLOCK_SIZE, 3);
    fs.write(Position::new(first.node(), 0), &full).unwrap();
    // Past the file-size limit.
    assert_eq!(
        fs.write(Position::new(first.node(), full.len() as u64), b"x"),
        Err(AxiomError::NoSpace)
    );
    assert_eq!(
        fs.write(Position::new(first.node(), u64::MAX), b"x"),
        Err(AxiomError::NoSpace)
    );
    // Three more blocks fit in the data budget; a four-block write does not,
    // and writes nothing.
    let big = pattern(4 * BLOCK_SIZE, 9);
    assert_eq!(
        fs.write(Position::new(second.node(), 0), &big),
        Err(AxiomError::NoSpace)
    );
    assert_eq!(fs.stat(second.node()).unwrap().size, 0);
    assert_eq!(fs.usage().data_bytes, 5 * BLOCK_SIZE as u64);
    fs.write(Position::new(second.node(), 0), &big[..3 * BLOCK_SIZE])
        .unwrap();
    assert_eq!(
        fs.write(Position::new(second.node(), 3 * BLOCK_SIZE as u64), b"y"),
        Err(AxiomError::NoSpace)
    );
    // Overwriting allocated blocks needs no space.
    fs.write(Position::new(second.node(), 10), b"overwrite")
        .unwrap();
    assert_eq!(read_all(&fs, first.node()), full);
    checked(&fs);
}

#[test]
fn stale_and_foreign_ids_are_not_found() {
    let mut fs = fs();
    let file = create(&mut fs, "f");
    let root = fs.root();
    fs.close(file.node());
    unlink(&mut fs, root, b"f").unwrap();
    assert_eq!(fs.stat(file.node()), Err(AxiomError::NotFound));
    assert_eq!(fs.open(file.node()), Err(AxiomError::NotFound));
    // Reusing the slot gives a new generation.
    let again = create(&mut fs, "g");
    assert_ne!(again.node(), file.node());
    assert_eq!(fs.stat(NodeId::from_raw(0xffff)), Err(AxiomError::NotFound));
    fs.close(file.node()); // closing a stale id does nothing
    checked(&fs);
}

#[test]
fn backends_may_leave_operations_unsupported() {
    struct ReadOnly;
    impl FileSystem for ReadOnly {
        fn root(&self) -> NodeId {
            NodeId::from_raw(1)
        }
        fn lookup(&self, _: NodeId, _: &str) -> Result<NodeId, AxiomError> {
            Err(AxiomError::NotFound)
        }
        fn open(&mut self, _: NodeId) -> Result<(), AxiomError> {
            Ok(())
        }
        fn close(&mut self, _: NodeId) {}
        fn open_count(&self) -> usize {
            0
        }
        fn stat(&self, _: NodeId) -> Result<Stat, AxiomError> {
            Ok(Stat {
                kind: NodeKind::Directory,
                size: 0,
            })
        }
        fn read(&self, _: Position, _: &mut [u8]) -> Result<usize, AxiomError> {
            Ok(0)
        }
        fn readdir(
            &self,
            _: Position,
            _: &mut [u8],
        ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
            Ok(None)
        }
    }
    let mut fs = ReadOnly;
    let root = fs.root();
    assert_eq!(mkdir(&mut fs, root, b"x"), Err(AxiomError::Unsupported));
    assert_eq!(unlink(&mut fs, root, b"x"), Err(AxiomError::Unsupported));
    assert_eq!(
        open(
            &mut fs,
            Location::new(root, b"x"),
            OpenOptions {
                create: true,
                ..OpenOptions::default()
            }
        ),
        Err(AxiomError::Unsupported)
    );
    assert_eq!(
        fs.write(Position::new(root, 0), b"x"),
        Err(AxiomError::Unsupported)
    );
}
