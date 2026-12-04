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

mod utils;
pub use utils::*;

use bgpgg::bgp::msg_update_types::{attr_flags, attr_type_code};
use conf::bgp::BgpConfig;
use std::net::Ipv4Addr;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

/// Read raw UPDATE bodies until one carries NLRI; return its path attributes bytes.
async fn read_raw_update_attrs(peer: &mut FakePeer) -> Vec<u8> {
    let stream = peer.stream.as_mut().unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            let mut header = [0u8; 19];
            stream.read_exact(&mut header).await.unwrap();
            let len = u16::from_be_bytes([header[16], header[17]]) as usize;
            let mut body = vec![0u8; len - 19];
            stream.read_exact(&mut body).await.unwrap();
            if header[18] != 2 {
                continue;
            }
            let wd_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            let attr_off = 2 + wd_len;
            let attr_len = u16::from_be_bytes([body[attr_off], body[attr_off + 1]]) as usize;
            let attrs = body[attr_off + 2..attr_off + 2 + attr_len].to_vec();
            if attr_off + 2 + attr_len < body.len() {
                return attrs;
            }
        }
    })
    .await
    .expect("timeout waiting for UPDATE with NLRI")
}

/// Return (AS_PATH value, declared segment lengths walked from its start).
fn find_as_path(attrs: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut cursor = 0;
    while cursor < attrs.len() {
        let flags = attrs[cursor];
        let code = attrs[cursor + 1];
        let (len, hdr) = if flags & attr_flags::EXTENDED_LENGTH != 0 {
            (
                u16::from_be_bytes([attrs[cursor + 2], attrs[cursor + 3]]) as usize,
                4,
            )
        } else {
            (attrs[cursor + 2] as usize, 3)
        };
        let value = attrs[cursor + hdr..cursor + hdr + len].to_vec();
        if code == attr_type_code::AS_PATH {
            let mut seg_lens = Vec::new();
            let mut off = 0;
            while off + 2 <= value.len() {
                seg_lens.push(value[off + 1]);
                if value[off + 1] == 0 {
                    break;
                }
                off += 2 + value[off + 1] as usize * 4;
            }
            return (value, seg_lens);
        }
        cursor += hdr + len;
    }
    panic!("no AS_PATH in UPDATE");
}

#[tokio::test]
async fn test_ebgp_prepend_overflows_255_asn_segment() {
    let mut config = BgpConfig::new(65001, "127.0.0.1:0", Ipv4Addr::new(1, 1, 1, 1), 300);
    add_passive_peer(&mut config, "127.0.0.2");
    add_passive_peer(&mut config, "127.0.0.3");
    let server = start_test_server(config).await;
    for addr in ["127.0.0.2", "127.0.0.3"] {
        apply_import_accept_all(&server, addr).await;
        apply_export_accept_all(&server, addr).await;
    }

    let mut sender = FakePeer::connect_and_handshake(
        Some("127.0.0.2"),
        &server,
        65002,
        Ipv4Addr::new(2, 2, 2, 2),
        Some(vec![build_capability_4byte_asn(65002)]),
    )
    .await;
    let mut receiver = FakePeer::connect_and_handshake(
        Some("127.0.0.3"),
        &server,
        65003,
        Ipv4Addr::new(3, 3, 3, 3),
        Some(vec![build_capability_4byte_asn(65003)]),
    )
    .await;

    // One AS_SEQUENCE with 255 ASNs (the maximum), first ASN is the peer's.
    let mut as_path_value = vec![2u8, 255];
    as_path_value.extend_from_slice(&65002u32.to_be_bytes());
    for asn in 1..255u32 {
        as_path_value.extend_from_slice(&(100_000 + asn).to_be_bytes());
    }
    let mut as_path_attr = vec![
        attr_flags::TRANSITIVE | attr_flags::EXTENDED_LENGTH,
        attr_type_code::AS_PATH,
    ];
    as_path_attr.extend_from_slice(&(as_path_value.len() as u16).to_be_bytes());
    as_path_attr.extend_from_slice(&as_path_value);

    let update = build_raw_update(
        &[],
        &[
            &attr_origin_igp(),
            &as_path_attr,
            &attr_next_hop(Ipv4Addr::new(127, 0, 0, 2)),
        ],
        &[24, 10, 0, 0],
        None,
    );
    sender.send_raw(&update).await;

    // Exported over eBGP: 65001 prepended -> 256 ASNs, which needs two segments.
    let attrs = read_raw_update_attrs(&mut receiver).await;
    let (value, seg_lens) = find_as_path(&attrs);
    assert!(
        !seg_lens.contains(&0),
        "AS_PATH segment length 0 is malformed: declared lengths {:?}, value {} bytes",
        seg_lens,
        value.len()
    );
    let declared: usize = seg_lens.iter().map(|l| 2 + *l as usize * 4).sum();
    assert_eq!(
        declared,
        value.len(),
        "segment lengths must cover the value"
    );
    assert_eq!(
        seg_lens.iter().map(|l| *l as usize).sum::<usize>(),
        256,
        "65001 + 255 received ASNs"
    );
}
