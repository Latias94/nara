mod arena;
use arena::*;
use nara_net::{drivers::*, reelback_core::*};
use serde_json::json;
use std::{
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

static STOP: AtomicBool = AtomicBool::new(false);
fn emit(event: serde_json::Value) {
    println!("{event}");
    io::stdout().flush().unwrap();
}
fn main() {
    ctrlc::set_handler(|| STOP.store(true, Ordering::Release)).unwrap();
    thread::spawn(|| {
        let _ = io::stdin().read_line(&mut String::new());
        STOP.store(true, Ordering::Release);
    });
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let handle = Handle::current();
    let addr: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
    let mut ticket = [0; 32];
    getrandom::fill(&mut ticket).unwrap();
    let auth = manifest()
        .auth_hook(move |bytes: &[u8]| {
            if bytes != ticket {
                emit(json!({"event":"rejected","code":401}));
                return Err(401);
            }
            Ok(PeerId(1))
        })
        .unwrap();
    let ip = addr.ip().to_string();
    let identity = SelfSignedIdentity::build_dev_lan([ip.as_str()], 12).unwrap();
    match std::env::args().nth(1).as_deref() {
        Some("dw5_wt") => {
            let server = NaraWebTransportServer::bind(
                addr,
                &identity,
                auth,
                Default::default(),
                &handle,
                Default::default(),
            )
            .unwrap();
            emit(
                json!({"event":"ready","url":format!("https://{}/",server.local_addr()),"pin":server.cert_sha256(),"token":ticket}),
            );
            serve(server);
        }
        Some("dw5_ws_fallback") => {
            let ws = NaraWsServer::bind(
                addr,
                auth,
                WebSocketConfig::wan_fallback(),
                &handle,
                Default::default(),
            )
            .unwrap();
            // UDP and TCP share a single authority. The first candidate must fail TLS before auth.
            let wt = NaraWebTransportServer::bind(
                ws.local_addr(),
                &identity,
                |_: &[u8]| -> Result<PeerId, u16> {
                    emit(json!({"event": "unexpectedAuth"}));
                    Err(403)
                },
                Default::default(),
                &handle,
                Default::default(),
            )
            .unwrap();
            emit(
                json!({"event":"ready","url":format!("ws://{}/",ws.local_addr()),"pin":wt.cert_sha256(),"token":ticket}),
            );
            serve(ws);
        }
        _ => panic!("expected DW5 scenario"),
    }
}
fn serve<D: TransportDriver>(driver: FramedEndpoint<D>) {
    let mut host = room(driver, 0);
    let start = Instant::now();
    let mut peer = None;
    let mut received = [false; END as usize];
    let mut limit = 0;
    let mut checkpoint = false;
    let mut sending = false;
    let mut finished = false;
    while !STOP.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
        assert!(start.elapsed() < Duration::from_secs(180), "host watchdog");
        let now = Timestamp(start.elapsed().as_micros() as u64);
        let poll = host.poll(now, Default::default());
        for event in poll.events {
            match event {
                ArenaRoomEvent::PeerConnected { session_id, .. } => {
                    assert!(peer.replace(session_id).is_none());
                    host.bind_peer_player(session_id, 1, &manifest()).unwrap();
                }
                ArenaRoomEvent::RemoteInputReceived { frame, .. } => {
                    if let Some(slot) = received.get_mut(frame.get() as usize) {
                        *slot = true;
                    }
                }
                ArenaRoomEvent::PeerDisconnected { .. } if finished => return,
                other => panic!("host event {other:?}"),
            }
        }
        let Some(id) = peer else { continue };
        for m in poll.control {
            assert_eq!(m.session, id);
            let frame = host.session().current_frame().get();
            match serde_json::from_slice(&m.payload).unwrap() {
                Control::Correct if limit == 0 => limit = HOLD,
                Control::Hidden if limit == HOLD && frame == HOLD => limit = CUT,
                Control::Visible if checkpoint && limit == CUT => {
                    let (cut, anchor) = host.queue_cached_checkpoint(id, 1).unwrap();
                    let digest_at_cut = digest(&host);
                    send(
                        &mut host,
                        id,
                        Control::Checkpoint {
                            frame: cut.get(),
                            prefix: anchor.running_prefix,
                            digest: digest_at_cut,
                        },
                        now,
                    );
                    sending = true;
                }
                Control::Resumed if checkpoint && limit == CUT => {
                    assert_eq!(host.bulk_reservations(id), (0, 0));
                    limit = END;
                }
                other => panic!("invalid host transition {frame} {other:?}"),
            }
        }
        if sending {
            match host.send_bulk_chunk(id, 1) {
                Ok(BulkSendStatus::Completed) => sending = false,
                Ok(BulkSendStatus::Sent) | Err(SendError::WouldBlock) => {}
                other => panic!("bulk {other:?}"),
            }
            host.flush(now);
        }
        let frame = host.session().current_frame().get();
        if frame >= limit || !received[frame as usize] {
            continue;
        }
        let result = host.advance(input(0, frame), now).unwrap();
        assert!(matches!(result, AdvanceOutcome::Advanced { .. }));
        settle(&mut host);
        if frame + 1 == CUT {
            let (cut, _) = host.cache_settled_checkpoint().unwrap();
            assert_eq!(cut, BeforeFrame(CUT));
            checkpoint = true;
            emit(json!({"event":"hidden","from":HOLD,"to":CUT,"digest":digest(&host)}));
        }
        if frame + 1 == END {
            assert!(received.iter().all(|v| *v));
            assert_eq!(
                host.session().frontier().committed(),
                Some(CompletedTick(END - 1))
            );
            let digest = digest(&host);
            let prefix = host.session().settled_log().running_prefix();
            emit(
                json!({"event":"complete","tick":END-1,"inputs":END,"digest":digest,"prefix":prefix}),
            );
            send(
                &mut host,
                id,
                Control::Complete {
                    tick: END - 1,
                    digest,
                    prefix,
                },
                now,
            );
            finished = true;
        }
    }
}
