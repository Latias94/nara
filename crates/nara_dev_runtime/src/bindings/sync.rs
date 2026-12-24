use super::*;
use crate::DevSyncPoll;
use nara_asset::sync as asset;
use nara_dev_protocol::session_rpc::*;
use std::time::Duration;

#[derive(nara_ecs::Resource)]
struct PresentationFence {
    id: u64,
    frame: Option<u64>,
    start: std::time::Instant,
    timeout: Duration,
}

pub(super) fn install(p: &mut DevRuntimeProviders) {
    p.set_sync_handlers(
        Arc::new(|w, q, out| {
            let timeout = Duration::from_millis(q.timeout_ms.unwrap_or(5000));
            let id = asset::begin_sync(
                w,
                match q.target_stage {
                    ReloadSyncStage::Observed => asset::ReloadSyncStage::Observed,
                    ReloadSyncStage::Applied => asset::ReloadSyncStage::Applied,
                    ReloadSyncStage::Presented => asset::ReloadSyncStage::Presented,
                },
                q.paths.clone(),
                timeout,
                out.presented_frame,
            );
            if q.target_stage == ReloadSyncStage::Presented {
                w.insert_resource(PresentationFence {
                    id,
                    frame: out.presented_frame,
                    start: std::time::Instant::now(),
                    timeout,
                });
            }
            Ok(id)
        }),
        Arc::new(|w, id, output_applicable, out| {
            // A coordinator can settle an unchanged reload immediately. A Presented
            // receipt still needs an output newer than the request's baseline.
            if let Some(f) = w.get_resource::<PresentationFence>()
                && f.id == id
                && output_applicable
                && !out.device_lost
                && !out.renderer_fallback
                && (f.timeout.is_zero() || f.start.elapsed() < f.timeout)
                && (out.presented_frame.is_none() || out.presented_frame == f.frame)
            {
                return DevSyncPoll::Pending {
                    needs_present: true,
                };
            }
            match asset::poll_sync(
                w,
                id,
                asset::ReloadPresentationState {
                    output_applicable,
                    output_frame_index: out.presented_frame,
                    renderer_generation: out.renderer_generation,
                    device_lost: out.device_lost,
                    renderer_fallback: out.renderer_fallback,
                },
            ) {
                asset::ReloadSyncPoll::Pending { needs_present } => {
                    DevSyncPoll::Pending { needs_present }
                }
                asset::ReloadSyncPoll::Complete(r) => {
                    w.remove_resource::<PresentationFence>();
                    let mut result = receipt(r);
                    if result.target_stage == ReloadSyncStage::Presented
                        && result.status == ReloadSyncStatus::Ok
                        && out.renderer_fallback
                    {
                        result.status = ReloadSyncStatus::Partial;
                        result.reached_stage = Some(ReloadSyncStage::Applied);
                        result.reason = Some(ReloadSyncReason::RendererFallback);
                    }
                    DevSyncPoll::Complete(result)
                }
            }
        }),
        Arc::new(asset::is_sync_idle),
    );
}
fn receipt(r: asset::ReloadSyncReceipt) -> ReloadSyncReceipt {
    let stage = |v| match v {
        asset::ReloadSyncStage::Observed => ReloadSyncStage::Observed,
        asset::ReloadSyncStage::Applied => ReloadSyncStage::Applied,
        asset::ReloadSyncStage::Presented => ReloadSyncStage::Presented,
    };
    let status = |v| match v {
        asset::ReloadSyncStatus::Ok => ReloadSyncStatus::Ok,
        asset::ReloadSyncStatus::Partial => ReloadSyncStatus::Partial,
        asset::ReloadSyncStatus::Rejected => ReloadSyncStatus::Rejected,
        asset::ReloadSyncStatus::TimedOut => ReloadSyncStatus::TimedOut,
    };
    let reason = |v| match v {
        asset::ReloadSyncReason::UnsupportedMode => ReloadSyncReason::UnsupportedMode,
        asset::ReloadSyncReason::Unchanged => ReloadSyncReason::Unchanged,
        asset::ReloadSyncReason::SnapshotOverride => ReloadSyncReason::SnapshotOverride,
        asset::ReloadSyncReason::Superseded => ReloadSyncReason::Superseded,
        asset::ReloadSyncReason::Deferred => ReloadSyncReason::Deferred,
        asset::ReloadSyncReason::ConsumerRejected => ReloadSyncReason::ConsumerRejected,
        asset::ReloadSyncReason::RendererFallback => ReloadSyncReason::RendererFallback,
        asset::ReloadSyncReason::DeviceLost => ReloadSyncReason::DeviceLost,
        asset::ReloadSyncReason::Timeout => ReloadSyncReason::Timeout,
        asset::ReloadSyncReason::MissingWatcher => ReloadSyncReason::MissingWatcher,
    };
    ReloadSyncReceipt {
        request_id: r.request_id,
        target_stage: stage(r.target_stage),
        reached_stage: r.reached_stage.map(stage),
        status: status(r.status),
        reason: r.reason.map(reason),
        input_generation: r.input_generation,
        renderer_generation: r.renderer_generation,
        output_frame_index: r.output_frame_index,
        products: r
            .products
            .into_iter()
            .map(|p| ReloadProductProof {
                source_id: p.source_id.to_string(),
                product_ref: p.product_ref,
                published_version: p.published_version,
                status: status(p.status),
                reason: p.reason.map(reason),
                detail: p.detail,
            })
            .collect(),
        consumers: r
            .consumers
            .into_iter()
            .map(|p| ReloadConsumerProof {
                consumer_id: p.consumer_id,
                kind: p.kind,
                accepted: p.accepted,
                reason: p.reason.map(reason),
                detail: p.detail,
            })
            .collect(),
    }
}
