use super::GpuContext;
#[cfg(feature = "timestamp-support")]
use super::timing::TimestampRecording;
use crate::{RenderTarget, RenderViewId, graph::PassId};

pub fn create_command_encoder(device: &wgpu::Device, label: &'static str) -> wgpu::CommandEncoder {
    device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) })
}

impl GpuContext {
    pub fn create_command_encoder(&self, label: &'static str) -> wgpu::CommandEncoder {
        create_command_encoder(self.device(), label)
    }
}

struct Group<'a, T, Close: FnMut(&mut T)> {
    target: &'a mut T,
    close: Close,
}

impl<T, Close: FnMut(&mut T)> Drop for Group<'_, T, Close> {
    fn drop(&mut self) {
        (self.close)(self.target);
    }
}

fn grouped<T, R>(target: &mut T, close: impl FnMut(&mut T), record: impl FnOnce(&mut T) -> R) -> R {
    let guard = Group { target, close };
    record(guard.target)
}

pub fn encoder_group<R>(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    record: impl FnOnce(&mut wgpu::CommandEncoder) -> R,
) -> R {
    encoder.push_debug_group(label);
    grouped(encoder, |encoder| encoder.pop_debug_group(), record)
}

pub fn insert_encoder_marker(encoder: &mut wgpu::CommandEncoder, label: &str) {
    encoder.insert_debug_marker(label);
}

pub fn render_pass_group<R>(
    pass: &mut wgpu::RenderPass<'_>,
    label: &str,
    record: impl FnOnce(&mut wgpu::RenderPass<'_>) -> R,
) -> R {
    pass.push_debug_group(label);
    grouped(pass, |pass| pass.pop_debug_group(), record)
}

pub fn insert_render_pass_marker(pass: &mut wgpu::RenderPass<'_>, label: &str) {
    pass.insert_debug_marker(label);
}

pub fn compute_pass_group<R>(
    pass: &mut wgpu::ComputePass<'_>,
    label: &str,
    record: impl FnOnce(&mut wgpu::ComputePass<'_>) -> R,
) -> R {
    pass.push_debug_group(label);
    grouped(pass, |pass| pass.pop_debug_group(), record)
}

pub fn insert_compute_pass_marker(pass: &mut wgpu::ComputePass<'_>, label: &str) {
    pass.insert_debug_marker(label);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuScopeKind {
    Frame,
    Target(RenderTarget),
    View(RenderViewId),
    Pass(PassId),
    Subpass(&'static str),
}

impl GpuScopeKind {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Frame => "nara.frame",
            Self::Target(RenderTarget::Window(_) | RenderTarget::PrimaryWindow) => {
                "nara.target.window"
            }
            Self::Target(RenderTarget::Image(_)) => "nara.target.image",
            Self::View(_) => "nara.view",
            Self::Pass(id) => id.0,
            Self::Subpass(label) => label,
        }
    }
}

pub(super) struct ScopeParts<'a> {
    pub encoder: &'a mut wgpu::CommandEncoder,
    #[cfg(feature = "timestamp-support")]
    pub timing: Option<&'a mut TimestampRecording>,
}

pub(super) trait ScopeContext {
    fn scope_parts(&mut self) -> ScopeParts<'_>;
}

pub(super) fn record_scope<T: ScopeContext, R>(
    context: &mut T,
    kind: GpuScopeKind,
    record: impl FnOnce(&mut T) -> R,
) -> R {
    let parts = context.scope_parts();
    parts.encoder.push_debug_group(kind.label());
    #[cfg(feature = "timestamp-support")]
    let index = parts
        .timing
        .and_then(|timing| timing.begin_nested_scope(parts.encoder, kind));
    grouped(
        context,
        |context| {
            let parts = context.scope_parts();
            #[cfg(feature = "timestamp-support")]
            if let (Some(index), Some(timing)) = (index, parts.timing) {
                timing.end_scope(parts.encoder, index);
            }
            parts.encoder.pop_debug_group();
        },
        record,
    )
}

#[cfg(test)]
mod tests {
    use super::grouped;

    #[test]
    fn nested_error_closes_in_reverse_order() {
        let mut events = Vec::new();
        let result = grouped(
            &mut events,
            |events| events.push("outer"),
            |events| {
                grouped(events, |events| events.push("inner"), |_| Err("stop"))?;
                Ok::<(), &str>(())
            },
        );
        assert_eq!(result, Err("stop"));
        assert_eq!(events, ["inner", "outer"]);
    }

    #[test]
    fn unwinding_closes_group() {
        let mut closed = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            grouped(&mut closed, |closed| *closed = true, |_| panic!("stop"));
        }));
        assert!(result.is_err());
        assert!(closed);
    }
}
