use super::*;

#[test]
fn requests_round_trip() {
    let mut out = [0u8; MAX_MESSAGE];
    let length = Request::Status.encode(&mut out);
    assert_eq!(Request::decode(&out[..length]), Ok(Request::Status));
    let data = [7u8; MAX_PING_DATA];
    let ping = Request::Ping {
        to: [10, 0, 2, 2],
        seq: 0x1234,
        timeout: 300,
        data: &data,
    };
    let length = ping.encode(&mut out);
    assert_eq!(length, 12 + MAX_PING_DATA);
    assert_eq!(Request::decode(&out[..length]), Ok(ping));
    assert_eq!(&out[..12], &[1, 3, 10, 0, 2, 2, 0x34, 0x12, 44, 1, 0, 0]);
}

#[test]
fn malformed_requests_are_refused() {
    let ping = |timeout: u32, data: usize| {
        let mut out = vec![1, PING, 10, 0, 2, 2, 1, 0];
        out.extend_from_slice(&timeout.to_le_bytes());
        out.resize(out.len() + data, 0);
        out
    };
    assert!(Request::decode(&ping(1, 0)).is_ok());
    assert!(Request::decode(&ping(MAX_PING_TIMEOUT, MAX_PING_DATA)).is_ok());
    for bad in [
        vec![],
        vec![1],
        vec![1, STATUS, 0],
        vec![1, CONNECT],
        vec![1, 99],
        vec![1, PING, 10, 0, 2, 2, 1, 0, 1, 0, 0],
        ping(0, 0),
        ping(MAX_PING_TIMEOUT + 1, 0),
        ping(1, MAX_PING_DATA + 1),
    ] {
        assert_eq!(Request::decode(&bad), Err(Status::BadRequest), "{bad:?}");
    }
    assert_eq!(Request::decode(&[2, STATUS]), Err(Status::Unsupported));
    assert_eq!(op_of(&[2, STATUS]), STATUS);
    assert_eq!(refusal(PING, Status::BadRequest), [1, PING, 6]);
    assert_eq!(
        reply_status(&refusal(PING, Status::BadRequest)),
        Some(Status::BadRequest)
    );
    assert_eq!(reply_status(&[2, PING, 0]), None);
}

#[test]
fn ping_replies_round_trip() {
    let reply = PingReply {
        status: Status::Ok,
        seq: 7,
        ttl: 64,
        rtt: 3,
        length: 32,
        matched: true,
    };
    assert_eq!(PingReply::decode(&reply.encode()), Some(reply));
    let failed = PingReply::failed(Status::Unreachable, 9);
    assert_eq!(PingReply::decode(&failed.encode()), Some(failed));
    let mut bad = reply.encode();
    bad[12] = 2;
    assert_eq!(PingReply::decode(&bad), None);
    bad = reply.encode();
    bad[2] = 200;
    assert_eq!(PingReply::decode(&bad), None);
    assert_eq!(PingReply::decode(&reply.encode()[..12]), None);
}

#[test]
fn status_replies_round_trip() {
    let mut counters = Counters {
        received: 1,
        sent: 2,
        send_failed: 3,
        arp_requests: 4,
        arp_replies: 5,
        echo_answered: 6,
        echo_replies: 7,
        dropped: [0; 7],
    };
    for (index, slot) in counters.dropped.iter_mut().enumerate() {
        *slot = 100 + index as u32;
    }
    let mut arp = [None; MAX_ARP];
    arp[0] = Some(ArpEntry {
        address: [10, 0, 2, 2],
        mac: [2, 0, 0, 0, 0, 1],
        state: ArpState::Reachable,
    });
    arp[1] = Some(ArpEntry {
        address: [10, 0, 2, 3],
        mac: [0; 6],
        state: ArpState::Failed,
    });
    let reply = StatusReply {
        mac: [0x52, 0x54, 0, 0x12, 0x34, 0x56],
        address: [10, 0, 2, 15],
        prefix: 24,
        device_ok: true,
        counters,
        arp,
    };
    let mut out = [0u8; MAX_MESSAGE];
    let length = reply.encode(&mut out);
    assert_eq!(StatusReply::decode(&out[..length]), Some(reply));
    assert_eq!(StatusReply::decode(&out[..length - 1]), None);
    let mut full = reply;
    full.arp = [arp[0]; MAX_ARP];
    let length = full.encode(&mut out);
    assert!(length <= MAX_MESSAGE);
    assert_eq!(StatusReply::decode(&out[..length]), Some(full));
    out[length - 1] = 9;
    assert_eq!(StatusReply::decode(&out[..length]), None);
}

#[test]
fn addresses_parse_strictly() {
    assert_eq!(parse_ipv4("10.0.2.2"), Some([10, 0, 2, 2]));
    assert_eq!(parse_ipv4("255.255.255.255"), Some([255; 4]));
    assert_eq!(parse_ipv4("0.0.0.0"), Some([0; 4]));
    for bad in [
        "",
        "10.0.2",
        "10.0.2.2.1",
        "10.0.2.256",
        "10.0.02.2",
        "10..2.2",
        "+1.0.0.0",
        "a.b.c.d",
        "10.0.2.2 ",
        "1000.0.0.1",
    ] {
        assert_eq!(parse_ipv4(bad), None, "{bad:?}");
    }
    assert_eq!(format!("{}", Ipv4([10, 0, 2, 15])), "10.0.2.15");
    assert_eq!(
        format!("{}", Mac([0x52, 0x54, 0, 0x12, 0x34, 0x56])),
        "52:54:00:12:34:56"
    );
}
