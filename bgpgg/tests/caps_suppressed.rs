// Copyright 2026 rogg Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! RFC 5492 capability suppression: once bgpgg falls back to a bare OPEN,
//! it must not use capabilities it never advertised (RFC 6793 4-byte ASN).

mod utils;
pub use utils::*;

use std::net::Ipv4Addr;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Read raw BGP messages until an UPDATE carrying AS_PATH; return the
/// AS_PATH attribute value bytes exactly as sent on the wire.
async fn read_raw_as_path(stream: &mut TcpStream) -> Vec<u8> {
    timeout(Duration::from_secs(5), async {
        loop {
            let mut hdr = [0u8; 19];
            stream.read_exact(&mut hdr).await.unwrap();
            let len = u16::from_be_bytes([hdr[16], hdr[17]]) as usize;
            let mut body = vec![0u8; len - 19];
            stream.read_exact(&mut body).await.unwrap();
            if hdr[18] != 2 {
                continue;
            }
            let wd_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            let mut i = 2 + wd_len;
            let attr_len = u16::from_be_bytes([body[i], body[i + 1]]) as usize;
            i += 2;
            let end = i + attr_len;
            while i < end {
                let flags = body[i];
                let code = body[i + 1];
                let (vlen, hlen) = if flags & 0x10 != 0 {
                    (u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize, 4)
                } else {
                    (body[i + 2] as usize, 3)
                };
                if code == 2 {
                    return body[i + hlen..i + hlen + vlen].to_vec();
                }
                i += hlen + vlen;
            }
        }
    })
    .await
    .expect("timeout waiting for UPDATE")
}

#[tokio::test]
async fn test_suppressed_caps_send_2byte_as_path() {
    let server = setup_server_with_passive_peer().await;

    // 1st connection: reject bgpgg's capabilities (RFC 5492 Section 5).
    let mut peer = FakePeer::connect(None, &server).await;
    let first_open = peer.read_open().await;
    assert!(
        !first_open.optional_params.is_empty(),
        "first OPEN should carry capabilities"
    );
    peer.send_raw(&build_raw_notification(2, 4, &[], None))
        .await;
    drop(peer);

    poll_until(
        || async {
            server.client.get_peers().await.is_ok_and(|peers| {
                peers
                    .iter()
                    .all(|p| p.state == bgpgg::grpc::proto::BgpState::Idle as i32)
            })
        },
        "peer back to Idle",
    )
    .await;

    // 2nd connection: bgpgg now sends a bare OPEN (no cap 65), so it is an
    // OLD speaker on this session per RFC 6793. The peer advertises cap 65.
    let mut peer = FakePeer::connect(None, &server).await;
    let second_open = peer.read_open().await;
    assert!(
        second_open.optional_params.is_empty(),
        "second OPEN should be bare after suppression"
    );
    let open = build_raw_open(
        65002,
        300,
        u32::from(Ipv4Addr::new(2, 2, 2, 2)),
        RawOpenOptions {
            capabilities: Some(vec![
                build_multiprotocol_capability_ipv4_unicast(),
                build_capability_4byte_asn(65002),
            ]),
            ..Default::default()
        },
    );
    peer.send_raw(&open).await;
    peer.read_keepalive().await;
    peer.send_keepalive().await;
    poll_peer_state(&server, bgpgg::grpc::proto::BgpState::Established).await;

    announce_route(
        &server,
        RouteParams::Ip(Box::new(IpRouteParams {
            prefix: "10.0.0.0/24".to_string(),
            next_hop: "1.1.1.1".to_string(),
            ..Default::default()
        })),
    )
    .await;

    // eBGP export prepends 65001. Cap 65 was not exchanged in both
    // directions, so AS_PATH must use 2-octet ASNs: [AS_SEQUENCE, 1, 0xFDE9].
    let as_path = read_raw_as_path(peer.stream.as_mut().unwrap()).await;
    assert_eq!(
        as_path,
        vec![2, 1, 0xFD, 0xE9],
        "AS_PATH sent with 4-octet ASNs although bgpgg's OPEN had no cap 65"
    );
}
