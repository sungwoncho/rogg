// Copyright 2025 bgpgg Authors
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

//! Tests for BGP session and timer errors per RFC 4271 Sections 6.5, 6.6

mod utils;
pub use utils::*;

use rogg::bgp::grpc::proto::BgpState;
use rogg::bgp::wire::msg::BgpMessage;
use rogg::bgp::wire::msg_notification::BgpError;
use rogg::telemetry::{MetricRecord, Sink};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::thread;
use tokio::time::{interval, timeout};

/// Keeps the server busy for `busy` when a session goes down.
struct BusyOnSessionDown {
    busy: Duration,
}

impl Sink for BusyOnSessionDown {
    fn emit(&self, record: &MetricRecord) {
        if record.name == "SessionDownCount" {
            thread::sleep(self.busy);
        }
    }
}

#[tokio::test]
async fn test_hold_timer_expiry() {
    let hold_timer_secs: u16 = 3;
    let mut config = bgp_config(
        65001,
        "127.0.0.1:0",
        Ipv4Addr::new(1, 1, 1, 1),
        hold_timer_secs,
    );
    add_passive_peer(&mut config, "127.0.0.1");
    let server = start_test_server(config).await;

    // FakePeer connects with same hold time but won't send keepalives
    let mut fake_peer = FakePeer::connect(None, &server).await;
    fake_peer
        .handshake_open(65002, Ipv4Addr::new(2, 2, 2, 2), hold_timer_secs)
        .await;
    fake_peer.handshake_keepalive().await;

    // Verify peer is established
    poll_until(
        || async {
            let peers = server.client.get_peers().await.unwrap_or_default();
            peers
                .iter()
                .any(|p| p.state == BgpState::Established as i32)
        },
        "Timeout waiting for peer to establish",
    )
    .await;

    // FakePeer does nothing - server should detect hold timer expiry and send NOTIFICATION
    let notif = fake_peer.read_notification().await;
    assert_eq!(*notif.error(), BgpError::HoldTimerExpired);

    let peer_ip = fake_peer.addr.clone();
    assert_metric(&server, "HoldTimerExpiredCount", &[("Peer", &peer_ip)], &[]).await;
    // HoldTimerExpired = code 4
    assert_metric(
        &server,
        "NotificationSentCount",
        &[("Peer", &peer_ip), ("Code", "4")],
        &[],
    )
    .await;
    assert_metric(
        &server,
        "SessionDownCount",
        &[("Peer", &peer_ip)],
        &[("Reason", "local-notification")],
    )
    .await;

    // Peer is configured, so it stays in the list but goes back to non-Established state
    poll_until(
        || async {
            let peers = server.client.get_peers().await.unwrap_or_default();
            peers
                .iter()
                .any(|p| p.state != BgpState::Established as i32)
        },
        "Timeout waiting for peer to leave Established after hold timer expiry",
    )
    .await;
}

/// Other sessions keep sending KEEPALIVEs and reading while the server works on
/// one peer's routes for longer than their hold time.
#[tokio::test]
async fn test_sessions_survive_busy_server() {
    let hold_time = 3;
    let mut config = bgp_config(65001, "127.0.0.1:0", Ipv4Addr::new(1, 1, 1, 1), hold_time);
    add_passive_peer(&mut config, "127.0.0.2");
    add_passive_peer(&mut config, "127.0.0.3");
    let server = start_single_worker_test_server(config).await;
    let busy = Duration::from_secs(5);
    server
        .telemetry
        .set_sink(Some(Arc::new(BusyOnSessionDown { busy })));

    let mut peers = Vec::new();
    for (addr, asn) in [("127.0.0.2", 65002), ("127.0.0.3", 65003)] {
        let mut peer = FakePeer::connect(Some(addr), &server).await;
        peer.handshake_open(asn, Ipv4Addr::new(2, 2, 2, 2), hold_time)
            .await;
        peer.handshake_keepalive().await;
        // End-of-RIB: the server knows the session is up.
        let message = peer.read_message().await;
        assert!(matches!(message, BgpMessage::Update(update) if update.is_eor()));
        peers.push(peer);
    }

    // The server is busy from here on.
    drop(peers.remove(0));
    let mut healthy = peers.remove(0);

    let mut keepalives = interval(Duration::from_secs(1));
    for _ in 0..busy.as_secs() + 2 {
        keepalives.tick().await;
        healthy.send_keepalive().await;
        timeout(
            Duration::from_secs(hold_time.into()),
            healthy.read_keepalive(),
        )
        .await
        .expect("no KEEPALIVE within the hold time while the server is busy");
    }
}

/// RFC 4271 Section 4.2: a negotiated hold time of 0 means no hold timer.
#[tokio::test]
async fn test_hold_time_zero_session_stays_up() {
    // (server hold time, peer hold time)
    let test_cases = [(180, 0), (0, 180), (0, 0)];

    for (server_hold, peer_hold) in test_cases {
        let mut config = bgp_config(65001, "127.0.0.1:0", Ipv4Addr::new(1, 1, 1, 1), server_hold);
        add_passive_peer(&mut config, "127.0.0.1");
        let server = start_test_server(config).await;

        let mut fake_peer = FakePeer::connect(None, &server).await;
        fake_peer
            .handshake_open(65002, Ipv4Addr::new(2, 2, 2, 2), peer_hold)
            .await;
        fake_peer.handshake_keepalive().await;

        let established = || async {
            server.client.get_peers().await.is_ok_and(|peers| {
                peers
                    .iter()
                    .any(|p| p.state == BgpState::Established as i32)
            })
        };
        poll_until(established, "Timeout waiting for peer to establish").await;
        poll_while(
            established,
            Duration::from_secs(2),
            &format!("Session dropped with hold times {server_hold}/{peer_hold}"),
        )
        .await;
    }
}

#[tokio::test]
async fn test_fsm_error_update_in_openconfirm() {
    let server = setup_server_with_passive_peer().await;

    // Connect and exchange OPEN only - server ends up in OpenConfirm
    let mut peer = FakePeer::connect(None, &server).await;
    peer.handshake_open(65002, Ipv4Addr::new(2, 2, 2, 2), 300)
        .await;

    // Send UPDATE while server is in OpenConfirm (should trigger FSM Error)
    let msg = build_raw_update(
        &[],
        &[
            &attr_origin_igp(),
            &attr_as_path_empty(),
            &attr_next_hop(Ipv4Addr::new(10, 0, 0, 1)),
        ],
        &[24, 10, 11, 12], // 10.11.12.0/24
        None,
    );
    peer.send_raw(&msg).await;

    let notif = peer.read_notification().await;
    assert_eq!(notif.error(), &BgpError::FiniteStateMachineError);
}
