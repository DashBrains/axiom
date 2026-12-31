use super::*;

#[test]
fn request_layout_and_validation() {
    let name = Name::new("Child_012.-").unwrap();
    let request = ProcessRequest {
        job: 4,
        fault_port: 0,
        version: Version::new(1, 20),
        flags: OUTLIVE_HANDLES,
        name,
    };
    let bytes = request.encode();
    assert_eq!(bytes.len(), 64);
    assert_eq!(&bytes[..8], &4u64.to_le_bytes());
    assert_eq!(&bytes[8..16], &[0; 8]);
    assert_eq!(&bytes[16..24], &[1, 0, 20, 0, 1, 0, 0, 0]);
    assert_eq!(&bytes[24..56], &name.encode());
    assert_eq!(&bytes[56..], &[0; 8]);
    assert_eq!(ProcessRequest::decode(&bytes), Ok(request));

    for (at, value) in [(8, 1), (20, 2), (24, b'\n'), (55, b'x'), (63, 1)] {
        let mut bad = bytes;
        bad[at] = value;
        assert_eq!(
            ProcessRequest::decode(&bad),
            Err(AxiomError::InvalidArgument)
        );
    }
    assert_eq!(Name::decode([b'A'; 32]).unwrap().as_str(), "A".repeat(32));
    for name in ["\"", "\n", "é", "a\0b"] {
        assert_eq!(Name::new(name), Err(AxiomError::InvalidArgument));
    }
}

#[test]
fn created_layout() {
    let created = ProcessCreated {
        process: Handle::from_raw(0x10001),
        address_space: Handle::from_raw(0x10002),
        entry_library: 0x8000,
    };
    let bytes = created.encode();
    let (words, _) = bytes.as_chunks::<8>();
    assert_eq!(
        words,
        [0x10001u64, 0x10002, 0x8000, 0].map(u64::to_le_bytes)
    );
    let mut with_extension = bytes;
    with_extension[24..].fill(0xff);
    assert_eq!(ProcessCreated::decode(&with_extension), Some(created));
}

#[test]
fn exit_layout_and_round_trips() {
    let fault = ExitInfo::Faulted(ExitFault {
        address: Some(0x1000),
        instruction: 0x8000,
        detail: 0x6_0000_000e,
        class: 1,
        cause: 2,
        access: 2,
    });
    let bytes = fault.encode();
    assert_eq!(&bytes[..8], &[0; 8]);
    assert_eq!(&bytes[8..16], &0x1000u64.to_le_bytes());
    assert_eq!(&bytes[16..24], &0x8000u64.to_le_bytes());
    assert_eq!(&bytes[24..32], &0x6_0000_000eu64.to_le_bytes());
    assert_eq!(
        &bytes[32..],
        &[
            2, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0
        ]
    );
    for info in [
        ExitInfo::Exited(u64::MAX),
        fault,
        ExitInfo::Ended,
        ExitInfo::JobEnded,
        ExitInfo::FaultPortClosed,
    ] {
        assert_eq!(ExitInfo::decode(&info.encode()), Some(info));
    }
    let mut with_extension = bytes;
    with_extension[52..].fill(0xff);
    assert_eq!(ExitInfo::decode(&with_extension), Some(fault));

    for (at, value) in [(0, 1), (36, 0), (40, 0), (44, 3), (48, 0)] {
        let mut bad = bytes;
        bad[at] = value;
        assert_eq!(ExitInfo::decode(&bad), None);
    }
}
