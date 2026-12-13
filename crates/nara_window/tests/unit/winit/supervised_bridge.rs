use super::*;

#[test]
fn would_block_preserves_order_and_does_not_discard_acknowledgments() {
    let mut dispatch = BridgeDispatch::default();
    for sequence in 1..=MAX_PENDING_ACKS as u64 {
        dispatch.pending.push_back(DevChannelFrame::ack(
            sequence,
            TOPIC_BRIDGE,
            DevFrameEncoding::Binary,
            vec![42],
        ));
    }
    assert!(dispatch.is_full());
    dispatch
        .flush_with(|_| Err(io::ErrorKind::WouldBlock.into()))
        .unwrap();
    assert!(dispatch.is_full());
    let mut delivered = Vec::new();
    dispatch
        .flush_with(|reply| {
            assert_eq!(reply.payload, [42]);
            delivered.push(reply.sequence);
            Ok(reply.sequence)
        })
        .unwrap();
    assert_eq!(delivered, [1, 2, 3, 4]);
    assert!(dispatch.pending.is_empty());
}
