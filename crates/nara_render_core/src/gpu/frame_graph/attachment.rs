use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttachmentRole {
    Color,
    Depth,
    Mask,
    #[default]
    Aux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttachmentInitial {
    Clear,
    Load,
    #[default]
    Undefined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttachmentEscape {
    #[default]
    Local,
    External,
    History,
}

/// A logical step can open several render passes, including one per transparent batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhysicalPassCount {
    SinglePhysicalPass,
    #[default]
    MultiPhysicalPass,
}

/// Intent for one written version. Metadata only, with no changes to WGPU descriptors or ops.
/// For Load, include the preceding version in the step's reads to declare the dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttachmentIntent {
    pub role: AttachmentRole,
    pub initial: AttachmentInitial,
    /// The clear or draw initializes the entire attachment.
    pub full_coverage: bool,
    /// Further work needs the stored contents beyond this step's declared reads.
    pub continuation: bool,
    pub escape: AttachmentEscape,
    pub physical_passes: PhysicalPassCount,
    /// Explicit permission to discard the final write when liveness allows it.
    pub discard: bool,
}

impl AttachmentIntent {
    pub const fn single_clear_discard(role: AttachmentRole) -> Self {
        Self {
            role,
            initial: AttachmentInitial::Clear,
            full_coverage: true,
            continuation: false,
            escape: AttachmentEscape::Local,
            physical_passes: PhysicalPassCount::SinglePhysicalPass,
            discard: true,
        }
    }
}

impl ViewGraph<'_> {
    /// Annotates exactly one write version. A new version needs its own opt-in.
    pub fn set_attachment_intent(
        &mut self,
        handle: GraphTextureHandle,
        intent: AttachmentIntent,
    ) -> Result<(), WgpuRenderError> {
        self.graph.set_intent(handle.resource, intent)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentWriteInfo {
    /// View step binding key, if this is a named view write.
    pub key: Option<GraphResourceKey>,
    pub intent: AttachmentIntent,
    pub write_is_discardable: bool,
    pub attachment_eligible_for_memoryless: bool,
}

impl AttachmentWriteInfo {
    /// Evaluate a planned write using its compiled version's liveness and physical descriptor.
    pub fn new(
        key: Option<GraphResourceKey>,
        intent: AttachmentIntent,
        dead: bool,
        descriptor: Option<&PooledTextureDescriptor>,
    ) -> Self {
        use wgpu::TextureUsages as Usage;
        let write_is_discardable =
            dead && !intent.continuation && intent.escape == AttachmentEscape::Local;
        let attachment_eligible_for_memoryless = write_is_discardable
            && intent.physical_passes == PhysicalPassCount::SinglePhysicalPass
            && intent.initial == AttachmentInitial::Clear
            && intent.full_coverage
            && intent.discard
            && descriptor.is_some_and(|d| {
                d.usage.contains(Usage::RENDER_ATTACHMENT)
                    && (Usage::RENDER_ATTACHMENT | Usage::TRANSIENT_ATTACHMENT).contains(d.usage)
                    && d.mip_level_count == 1
                    && d.dimension == wgpu::TextureDimension::D2
            });
        Self {
            key,
            intent,
            write_is_discardable,
            attachment_eligible_for_memoryless,
        }
    }
}

impl RenderGraphPassInfo {
    pub fn write_is_discardable(&self, key: GraphResourceKey) -> bool {
        self.attachments
            .iter()
            .any(|a| a.key == Some(key) && a.write_is_discardable)
    }
    pub fn attachment_eligible_for_memoryless(&self, key: GraphResourceKey) -> bool {
        self.attachments
            .iter()
            .any(|a| a.key == Some(key) && a.attachment_eligible_for_memoryless)
    }
}
