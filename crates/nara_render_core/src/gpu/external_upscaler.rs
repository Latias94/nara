//! Native adapter ABI. Only the render host may submit work.
use super::{AdapterFacts, GpuEpoch, SubmissionTicket, TemporalReset, TemporalViewId};
use crate::{Extent2d, ImageRegion, RenderViewId, TemporalSampling};
use std::{
    collections::HashMap,
    ops::RangeInclusive,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BackendKey {
    view: TemporalViewId,
    backend: u64,
    generation: u64,
}
type Failures = HashMap<BackendKey, ExternalUpscalerError>;

/// Failure decisions belong to one capture and its replans. A new capture probes again.
#[derive(Clone, Default)]
pub struct ExternalRetryBatch(Arc<Mutex<Failures>>);
impl ExternalRetryBatch {
    pub fn same_batch(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn failure(
        &self,
        view: TemporalViewId,
        backend: u64,
        generation: u64,
    ) -> Option<ExternalUpscalerError> {
        self.0
            .lock()
            .unwrap()
            .get(&BackendKey {
                view,
                backend,
                generation,
            })
            .copied()
    }
    pub fn record_failure(
        &self,
        view: TemporalViewId,
        backend: u64,
        generation: u64,
        error: ExternalUpscalerError,
    ) {
        if error != ExternalUpscalerError::DeviceLost {
            self.0.lock().unwrap().insert(
                BackendKey {
                    view,
                    backend,
                    generation,
                },
                error,
            );
        }
    }
}

/// Every encoding path holds the same device-local backend slot until retirement.
#[derive(Clone, Default)]
pub struct SerialSlots(std::rc::Rc<std::cell::RefCell<std::collections::HashSet<u64>>>);
pub struct SerialLease {
    slots: SerialSlots,
    backend: u64,
}
impl SerialSlots {
    pub fn busy(&self, backend: u64) -> bool {
        self.0.borrow().contains(&backend)
    }
    pub fn acquire(&self, backend: u64) -> Result<SerialLease, super::WgpuRenderError> {
        if !self.0.borrow_mut().insert(backend) {
            return Err(super::WgpuRenderError::GpuBoundaryBusy);
        }
        Ok(SerialLease {
            slots: self.clone(),
            backend,
        })
    }
}
impl Drop for SerialLease {
    fn drop(&mut self) {
        self.slots.0.borrow_mut().remove(&self.backend);
    }
}

pub trait NativeReconstructionDispatcher: 'static {
    /// Recovery strategy of an explicitly prepared view, if any.
    fn explicit_recovery(&self, _view: TemporalViewId, _backend: u64) -> Option<UpscalerRecovery> {
        None
    }

    fn backend(&mut self, id: u64) -> Option<&mut dyn ExternalUpscalerBackend>;
    fn reset_device(&mut self, epoch: GpuEpoch);
}

pub trait ExternalUpscalerBackend: 'static {
    fn id(&self) -> u64;
    fn probe(
        &self,
        request: &ExternalUpscalerRequest,
    ) -> Result<ExternalUpscalerSupport, ExternalUpscalerError>;
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        plan: &ExternalUpscalerPlan,
    ) -> Result<ExternalUpscalerInstance, ExternalUpscalerError>;
    /// An error invalidates the entire encoder. Never submit work from the adapter.
    fn encode(
        &mut self,
        instance: ExternalUpscalerInstance,
        encoder: &mut wgpu::CommandEncoder,
        frame: ExternalUpscalerFrame<'_>,
    ) -> Result<ExternalUpscalerAttempt, ExternalUpscalerError>;
    fn settle(&mut self, attempt: ExternalUpscalerAttempt, outcome: ExternalUpscalerOutcome);
    fn retire_view(&mut self, instance: ExternalUpscalerInstance);
    fn reset_device(&mut self, epoch: GpuEpoch);
}

pub struct UpscalerTexture<'a> {
    pub view: &'a wgpu::TextureView,
    pub region: ImageRegion,
    pub format: wgpu::TextureFormat,
}

pub struct ExternalUpscalerFrame<'a> {
    pub view_id: RenderViewId,
    pub sampling: TemporalSampling,
    pub reset: TemporalReset,
    pub color: UpscalerTexture<'a>,
    pub depth: UpscalerTexture<'a>,
    pub motion: UpscalerTexture<'a>,
    pub reactive: UpscalerTexture<'a>,
    pub exposure: Option<UpscalerTexture<'a>>,
    pub output: UpscalerTexture<'a>,
    pub scene_pre_exposure: f32,
    pub previous_pre_exposure: f32,
    pub delta_seconds: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalUpscalerOutcome {
    Committed(SubmissionTicket),
    Aborted(Option<SubmissionTicket>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionVectorConvention {
    /// Stable viewport UV with +Y down. zw carry predicted previous log depth and surface class.
    CurrentMinusPreviousUv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscalerHdrDomain {
    SceneLinearPremultiplied,
    PreExposedLinearPremultiplied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpscalerResources<T> {
    pub color: T,
    pub depth: T,
    pub motion: T,
    pub reactive: T,
    pub exposure: Option<T>,
    pub output: T,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpscalerTextureSpec {
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
}

impl UpscalerResources<UpscalerTextureSpec> {
    pub fn supports(self, usage: UpscalerResources<wgpu::TextureUsages>) -> bool {
        usage
            .exposure
            .is_none_or(|u| self.exposure.is_some_and(|s| s.usage.contains(u)))
            && [
                (self.color, usage.color),
                (self.motion, usage.motion),
                (self.depth, usage.depth),
                (self.reactive, usage.reactive),
                (self.output, usage.output),
            ]
            .into_iter()
            .all(|(spec, u)| spec.usage.contains(u))
    }
}

#[derive(Clone, Debug)]
pub struct ExternalUpscalerRequest {
    pub adapter: AdapterFacts,
    pub epoch: GpuEpoch,
    pub display: Extent2d,
    pub max_render: Extent2d,
    pub scale: RangeInclusive<f32>,
    pub resources: UpscalerResources<UpscalerTextureSpec>,
    pub motion: MotionVectorConvention,
    pub hdr: UpscalerHdrDomain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscalerRecovery {
    Rollback,
    /// Serialize attempts and destroy private history on failure. Reset only reconstruction.
    SerialReset,
}

#[derive(Clone, Debug)]
pub struct ExternalUpscalerSupport {
    pub min_display: Extent2d,
    pub max_display: Extent2d,
    pub min_render: Extent2d,
    pub max_render: Extent2d,
    pub scale: RangeInclusive<f32>,
    pub required_usage: UpscalerResources<wgpu::TextureUsages>,
    pub max_private_bytes: u64,
    pub max_in_flight: u8,
    pub recovery: UpscalerRecovery,
}

#[derive(Clone, Debug)]
pub struct ExternalUpscalerPlan {
    pub view: TemporalViewId,
    pub backend_generation: u64,
    pub quality_mode: u64,
    /// Final formats, usages and dimensions after capability and byte admission.
    pub admitted: ExternalUpscalerRequest,
    pub private_bytes: u64,
    pub max_in_flight: u8,
    pub recovery: UpscalerRecovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExternalUpscalerInstance {
    pub epoch: GpuEpoch,
    pub backend_generation: u64,
    pub id: u64,
}

/// Owned token consumed once by settle.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ExternalUpscalerAttempt {
    pub instance: ExternalUpscalerInstance,
    pub id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExternalUpscalerError {
    #[error("upscaler unavailable")]
    Unavailable,
    #[error("unsupported upscaler request")]
    Unsupported,
    #[error("upscaler memory budget exceeded")]
    BudgetExceeded,
    #[error("upscaler preparation failed")]
    PrepareFailed,
    #[error("upscaler encoding failed")]
    EncodeFailed,
    #[error("upscaler device lost")]
    DeviceLost,
    #[error("duplicate upscaler backend {0}")]
    DuplicateBackend(u64),
}
