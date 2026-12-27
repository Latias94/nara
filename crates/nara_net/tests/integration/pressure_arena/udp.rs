use super::{
    duel::{duel, manifest},
    fixture::*,
};
use nara_net::{
    drivers::{NaraUdpClient, NaraUdpServer, UdpPsk},
    participant::SettledHostEffect,
    reelback_core::*,
    sync_test::SyncLog,
};
use std::time::{Duration, Instant};
pub fn loopback(
    factory: impl Fn() -> Sim,
    checkpoint: &[u8],
) -> (SyncLog, Vec<SettledHostEffect>, Vec<u8>) {
    let psk = || UdpPsk::new([17; 32]);
    let auth = manifest()
        .auth_hook(|ticket: &[u8]| {
            if ticket == b"duel" {
                Ok(PeerId(1))
            } else {
                Err(1)
            }
        })
        .unwrap();
    let server = NaraUdpServer::bind(
        (std::net::Ipv4Addr::LOCALHOST, 0),
        psk(),
        auth,
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let client = NaraUdpClient::connect(
        server.local_addr().unwrap(),
        psk(),
        manifest().auth_payload(b"duel").unwrap(),
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let start = Instant::now();
    duel(
        factory,
        [Box::new(server), Box::new(client)],
        checkpoint,
        false,
        || {
            assert!(start.elapsed() < Duration::from_secs(90), "UDP deadline");
            std::thread::yield_now();
            Timestamp(start.elapsed().as_micros() as u64)
        },
    )
}
