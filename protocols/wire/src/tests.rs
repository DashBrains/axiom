use super::*;
use core::num::NonZeroU16;

record! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Mixed {
        short: u16,
        word: u32,
        wide: u64,
        bytes: [u8; 2],
        flag: bool,
    }
}

#[test]
fn primitives_have_one_encoding() {
    let expected = [
        0x22, 0x11, 0x66, 0x55, 0x44, 0x33, 0x0f, 0x0e, 0x0d, 0x0c, 0x0b, 0x0a, 0x09, 0x08, 0xaa,
        0xbb, 1,
    ];
    let fields = Mixed {
        short: 0x1122,
        word: 0x33445566,
        wide: 0x08090a0b0c0d0e0f,
        bytes: [0xaa, 0xbb],
        flag: true,
    };
    let mut bytes = [0; Mixed::MAX];
    let mut writer = Writer::new(&mut bytes);
    assert_eq!(fields.write(&mut writer), Ok(()));
    assert_eq!(bytes, expected);
    assert_eq!(Mixed::read(&mut Reader::new(&expected)), Ok(fields));

    for size in 0..expected.len() {
        assert_eq!(
            Mixed::read(&mut Reader::new(&expected[..size])),
            Err(Error::Short)
        );
    }
    bytes[16] = 2;
    assert_eq!(
        Mixed::read(&mut Reader::new(&bytes)),
        Err(Error::InvalidValue)
    );
}

#[test]
fn lists_are_counted_and_tails_are_bounded() {
    let mut reader = Reader::new(&[2, 1, 2]);
    let list = [Some(1), Some(2), None];
    assert_eq!(<[Option<u8>; 3]>::read(&mut reader), Ok(list));
    assert_eq!(reader.finish(), Ok(()));

    let mut bytes = [0; 3];
    assert_eq!(list.write(&mut Writer::new(&mut bytes)), Ok(()));
    assert_eq!(bytes, [2, 1, 2]);
    assert_eq!(
        [None, Some(1_u8)].write(&mut Writer::new(&mut bytes)),
        Err(Error::InvalidValue)
    );
    assert_eq!(
        <[Option<u8>; 1]>::read(&mut Reader::new(&bytes)),
        Err(Error::TooLong)
    );
    assert_eq!(tail::<1, 2>(&bytes), Err(Error::TooLong));
    assert_eq!(tail::<1, 2>(&[]), Err(Error::InvalidValue));
    assert_eq!(tail::<1, 2>(&bytes[..1]), Ok(&[2][..]));
}

#[test]
fn correlation_requires_both_fields_and_services_copy_the_whole_id() {
    let request = [0x53, 0xff, 8];
    let (header, body) = RequestHeader::read(&request).unwrap();
    assert_eq!(body, &[]);
    assert_eq!(header.reply_bytes(42), [0x53, 0xff, 136, 42]);
    assert_eq!(
        header.reply(&[0x53, 0xff, 136, 42]),
        Ok((Outcome(42), &[][..]))
    );
    assert_eq!(header.reply(&[0x52, 0xff, 136, 42]), Err(Error::WrongReply));
    assert_eq!(header.reply(&[0x53, 0xff, 137, 42]), Err(Error::WrongReply));
    assert_eq!(RequestHeader::read(&[0, 0, 8]), Err(Error::InvalidValue));
    assert_eq!(
        RequestHeader::read(&[1, 0, 128]),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        RequestHeader::new(NonZeroU16::new(0x8000).unwrap(), 8),
        Err(Error::InvalidValue)
    );
    assert!(!Outcome(42).may_have_changed());
    assert!(Outcome(222).may_have_changed());
}

#[test]
fn hello_is_strict_and_checks_the_offered_version() {
    let supported = Version {
        protocol: NETWORK,
        major: 2,
        minor: 0,
    };
    let hello = Hello::new(supported);
    assert_eq!(hello.encode(), [1, 0, 0, 1, 0, 2, 0]);
    assert_eq!(Hello::decode(&hello.encode(), 1), Ok(hello));
    assert_eq!(Hello::decode(&hello.encode(), 0), Err(Error::WrongHandles));

    let accepted = HelloReply {
        status: HelloStatus::Accepted.into(),
        version: supported,
    };
    assert_eq!(accepted.encode(hello), [1, 0, 128, 0, 1, 0, 2, 0]);
    assert_eq!(
        HelloReply::decode(hello, &accepted.encode(hello), 0),
        Ok(accepted)
    );

    for unsupported in [
        Version {
            protocol: WORD_COUNT,
            ..supported
        },
        Version {
            major: 3,
            ..supported
        },
        Version {
            minor: 1,
            ..supported
        },
    ] {
        let wrong = Hello::new(unsupported);
        assert!(!supported.supports(unsupported));
        let refusal = HelloReply {
            status: HelloStatus::Unsupported.into(),
            version: supported,
        };
        assert_eq!(
            HelloReply::decode(wrong, &refusal.encode(wrong), 0),
            Ok(refusal)
        );
        assert_eq!(
            HelloReply::decode(wrong, &accepted.encode(wrong), 0),
            Err(Error::InvalidValue)
        );
    }

    let unknown = HelloReply {
        status: Outcome(201),
        version: supported,
    };
    assert_eq!(
        HelloReply::decode(hello, &unknown.encode(hello), 0),
        Ok(unknown)
    );

    let mut extra = hello.encode().to_vec();
    extra.push(0);
    assert_eq!(Hello::decode(&extra, 1), Err(Error::Trailing));
}

#[test]
fn hello_decision_prefers_compatibility_before_capacity() {
    let version = Version {
        protocol: NETWORK,
        major: 2,
        minor: 1,
    };
    let compatible = Hello::new(Version {
        minor: 0,
        ..version
    });
    let incompatible = Hello::new(Version {
        major: 3,
        ..version
    });
    assert_eq!(
        HelloReply::negotiate(compatible, version, ClientRoom::Available),
        HelloReply {
            status: HelloStatus::Accepted.into(),
            version,
        }
    );
    assert_eq!(
        HelloReply::negotiate(compatible, version, ClientRoom::Full),
        HelloReply {
            status: HelloStatus::Busy.into(),
            version,
        }
    );
    assert_eq!(
        HelloReply::negotiate(incompatible, version, ClientRoom::Full),
        HelloReply {
            status: HelloStatus::Unsupported.into(),
            version,
        }
    );
}
