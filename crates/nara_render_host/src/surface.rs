use nara_render_core::{
    Extent2d,
    gpu::{
        GpuBoundary, GpuCallbackHub, GpuContext, GpuEpoch, SurfaceFrameTarget, SurfaceImageLease,
        WgpuRenderError,
    },
};
use nara_window::{
    PresentMode, WindowId,
    backend::{
        BackendWindowHandles, WindowPresentationStamp, WindowSurfaceLease, WindowSurfaceLifecycle,
        WindowTargetError,
    },
};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum SurfaceError {
    #[error(transparent)]
    Target(#[from] WindowTargetError),
    #[error("could not create the WGPU surface: {0}")]
    Create(#[from] wgpu::CreateSurfaceError),
    #[error("the WGPU surface does not support the requested extent or format")]
    Unsupported,
    #[error("WGPU could not validate surface acquisition")]
    Validation,
    #[error(transparent)]
    Gpu(#[from] WgpuRenderError),
}

// Both owners release the backend window source before the lease. A lifecycle
// probe needs the real source and lease, but never configures a swapchain.
enum SurfaceOwner {
    Native(wgpu::Surface<'static>),
    #[cfg(all(test, not(target_family = "wasm")))]
    Probe {
        _source: nara_window::backend::WindowSurfaceHandleSource,
    },
}

impl SurfaceOwner {
    fn native(&self) -> &wgpu::Surface<'static> {
        match self {
            Self::Native(surface) => surface,
            #[cfg(all(test, not(target_family = "wasm")))]
            Self::Probe { .. } => unreachable!("lifecycle probes cannot draw"),
        }
    }
}

pub struct DesktopSurface {
    pub window: WindowId,
    // WGPU drops its backend surface before the owned WindowSurfaceHandleSource.
    // Keep this before the lease on implicit Drop (including cancelled worker replies).
    handle: SurfaceOwner,
    lease: Arc<WindowSurfaceLease>,
    // Allocate once per configuration. Each frame moves just the pointer out and back.
    configured: Option<Box<ConfiguredSurface>>,
    next_presentation_sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConfiguredSurface {
    latency: u32,
    binding: nara_window::SurfaceBindingGen,
    epoch: GpuEpoch,
    extent: Extent2d,
    requested: PresentMode,
    format: wgpu::TextureFormat,
    present_mode: wgpu::PresentMode,
}

impl ConfiguredSurface {
    // Format and resolved present mode belong to this binding and adapter.
    // Outdated/lost textures clear the cache before capabilities are re-read.
    fn reusable(
        &self,
        current: &WindowSurfaceLifecycle,
        epoch: GpuEpoch,
        requested: PresentMode,
        latency: u32,
    ) -> bool {
        self.matches(current, epoch) && self.requested == requested && self.latency == latency
    }
    fn matches(&self, current: &WindowSurfaceLifecycle, epoch: GpuEpoch) -> bool {
        self.binding == current.stamp.binding
            && self.epoch == epoch
            && (self.extent.width, self.extent.height)
                == (
                    current.resolution.physical_width,
                    current.resolution.physical_height,
                )
    }
}

// A successful acquisition takes the cached configuration. Only queue.present
// returns it, so cancellation and all failures force Vulkan to rebuild the slot.
struct SwapchainSlot<T>(T);

impl<T> SwapchainSlot<T> {
    fn acquire(configured: &mut Option<T>) -> Result<Self, SurfaceError> {
        configured.take().map(Self).ok_or(SurfaceError::Validation)
    }
    fn presented(self, configured: &mut Option<T>) {
        *configured = Some(self.0);
    }
}

#[test]
fn unpresented_slot_forces_same_configuration_to_be_rebuilt() {
    let mut configured = Some(42);
    {
        let _frame = SwapchainSlot::acquire(&mut configured).unwrap();
    }
    assert_eq!(configured, None);
    configured = Some(42);
    SwapchainSlot::acquire(&mut configured)
        .unwrap()
        .presented(&mut configured);
    assert_eq!(configured, Some(42));
}

struct Acquisition {
    lease: Arc<WindowSurfaceLease>,
    permit: nara_window::PresentationPermit,
}
impl Drop for Acquisition {
    fn drop(&mut self) {
        self.lease.discard_permit(self.permit);
    }
}

pub enum SurfaceAcquisition<'surface> {
    Ready(SurfaceFrame<'surface>),
    Skipped,
    Retry,
    Occluded,
    Reconfigure,
    Lost,
}

/// A drawable frame that keeps its surface borrowed through presentation or discard.
pub struct SurfaceFrame<'surface> {
    configured: &'surface mut Option<Box<ConfiguredSurface>>,
    image: AcquiredImage,
}

// The worker transfers this image together with its surface. No view borrows
// the host stack, and dropping an unread reply still discards its permit.
pub(crate) struct AcquiredImage {
    texture: wgpu::SurfaceTexture,
    presentation_sequence: u64,
    acquisition: Acquisition,
    slot: SwapchainSlot<Box<ConfiguredSurface>>,
    _image: SurfaceImageLease,
}

/// The wrapper borrows the acquired frame. The raw view exposed through
/// [SurfaceFrameTarget::texture_view] is cloneable. Callers must drop all clones
/// before presentation, discard, surface reconfiguration or release.
pub struct SurfaceFrameView<'frame> {
    view: wgpu::TextureView,
    _frame: std::marker::PhantomData<&'frame SurfaceFrame<'frame>>,
}

impl SurfaceFrameView<'_> {
    pub(crate) fn view(&self) -> &wgpu::TextureView {
        &self.view
    }
}

impl SurfaceFrameTarget for SurfaceFrame<'_> {
    type View<'a>
        = SurfaceFrameView<'a>
    where
        Self: 'a;

    fn format(&self) -> wgpu::TextureFormat {
        SurfaceFrame::format(self)
    }

    fn create_view(&self) -> Self::View<'_> {
        SurfaceFrame::create_view(self)
    }

    fn texture_view<'a, 'b>(view: &'a Self::View<'b>) -> &'a wgpu::TextureView
    where
        Self: 'b,
    {
        view.view()
    }
}

impl SurfaceFrame<'_> {
    pub fn format(&self) -> wgpu::TextureFormat {
        self.image.slot.0.format
    }

    #[cfg(feature = "winit")]
    pub(crate) fn permit(&self) -> nara_window::PresentationPermit {
        self.image.acquisition.permit
    }

    pub fn present_mode(&self) -> wgpu::PresentMode {
        self.image.slot.0.present_mode
    }

    pub fn extent(&self) -> Extent2d {
        let size = self.image.texture.texture.size();
        Extent2d {
            width: size.width,
            height: size.height,
        }
    }

    /// The borrow checker prevents moving the frame while its wrapper is still used.
    ///
    /// ```compile_fail
    /// use nara_render_core::gpu::GpuContext;
    /// use nara_render_host::{DesktopSurface, SurfaceAcquisition};
    /// fn present_with_live_view(surface: &mut DesktopSurface, gpu: &GpuContext) {
    ///     if let Ok(SurfaceAcquisition::Ready(frame)) = surface.acquire(gpu) {
    ///         let view = frame.create_view();
    ///         frame.present(gpu, 1).unwrap();
    ///         drop(view);
    ///     }
    /// }
    /// ```
    ///
    /// A raw borrow through the public trait cannot outlive the wrapper either.
    ///
    /// ```compile_fail
    /// use nara_render_core::gpu::SurfaceFrameTarget;
    /// use nara_render_host::SurfaceFrame;
    /// fn borrow_after_drop(frame: &SurfaceFrame<'_>) {
    ///     let view = frame.create_view();
    ///     let raw = SurfaceFrame::texture_view(&view);
    ///     drop(view);
    ///     let _copy = raw.clone();
    /// }
    /// ```
    ///
    /// Cloning the raw handle is legal Rust. Keeping that clone past presentation,
    /// discard, reconfiguration or release violates the host contract.
    ///
    /// ```
    /// use nara_render_core::gpu::SurfaceFrameTarget;
    /// use nara_render_host::SurfaceFrame;
    /// fn record(frame: &SurfaceFrame<'_>) {
    ///     let view = frame.create_view();
    ///     let copy: wgpu::TextureView = SurfaceFrame::texture_view(&view).clone();
    ///     drop(view);
    ///     // Finish recording and release the owned handle within this frame.
    ///     drop(copy);
    /// }
    /// ```
    pub fn create_view(&self) -> SurfaceFrameView<'_> {
        let view = self
            .image
            .texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.format()),
                ..Default::default()
            });
        SurfaceFrameView {
            view,
            _frame: std::marker::PhantomData,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn into_image(self) -> AcquiredImage {
        self.image
    }

    pub fn present(
        self,
        context: &GpuContext,
        frame_index: u64,
    ) -> Result<Option<WindowPresentationStamp>, WgpuRenderError> {
        self.present_timed(
            context,
            frame_index,
            #[cfg(feature = "gpu-resource-stats")]
            &mut 0,
        )
    }
    pub(crate) fn present_timed(
        self,
        context: &GpuContext,
        frame_index: u64,
        #[cfg(feature = "gpu-resource-stats")] wait_ns: &mut u64,
    ) -> Result<Option<WindowPresentationStamp>, WgpuRenderError> {
        let Self { image, configured } = self;
        let permit = image.acquisition.permit;
        let stamp = WindowPresentationStamp {
            surface: permit.surface(),
            gpu_epoch: permit.gpu_epoch(),
            frame_index,
            presentation_sequence: image.presentation_sequence,
            external_texture_revision: None,
        };
        context
            .present_with(&image.acquisition.lease, permit, stamp, |queue| {
                #[cfg(feature = "gpu-resource-stats")]
                measure_wait(wait_ns, bevy_platform::time::Instant::now, || {
                    queue.present(image.texture)
                });
                #[cfg(not(feature = "gpu-resource-stats"))]
                queue.present(image.texture);
                image.slot.presented(configured);
            })
            .map(|confirmed| confirmed.then_some(stamp))
    }
}

impl DesktopSurface {
    pub fn new(
        instance: &wgpu::Instance,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) -> Result<Self, SurfaceError> {
        let (source, lease) = handles.acquire_surface(window)?.into_parts();
        let handle = SurfaceOwner::Native(instance.create_surface(source)?);
        Ok(Self::from_owner(window, handle, lease))
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn probe(handles: &BackendWindowHandles, window: WindowId) -> Self {
        let (source, lease) = handles.acquire_surface(window).unwrap().into_parts();
        Self::from_owner(window, SurfaceOwner::Probe { _source: source }, lease)
    }

    fn from_owner(window: WindowId, handle: SurfaceOwner, lease: WindowSurfaceLease) -> Self {
        Self {
            window,
            handle,
            next_presentation_sequence: lease.next_presentation_sequence(),
            lease: Arc::new(lease),
            configured: None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.lease.surface_generation()
    }

    pub fn configured_format(&self) -> Option<wgpu::TextureFormat> {
        self.configured.as_ref().map(|config| config.format)
    }

    /// Forces swapchain reconfiguration on the next frame without clearing the last presented
    /// observation. Required whenever an acquired surface texture is dropped unpresented
    /// (wgpu-hal Vulkan `discard_texture` is a no-op; see wgpu#5723).
    pub fn mark_reconfigure(&mut self) {
        self.configured = None;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn compatible_surface(&self) -> &wgpu::Surface<'static> {
        self.handle.native()
    }

    pub fn configure(
        &mut self,
        context: &GpuContext,
        extent: Extent2d,
        requested: PresentMode,
        pacing: nara_render_settings::FramePacingConfig,
    ) -> Result<bool, SurfaceError> {
        let latency = pacing.effective_limit();
        let _operation = self.lease.lock_operations();
        let Some((current, owner)) = configuration_boundary(context.callbacks(), &self.lease)?
        else {
            return Ok(false);
        };
        if current.resolution.physical_width != extent.width
            || current.resolution.physical_height != extent.height
        {
            return Ok(false);
        }
        if self
            .configured
            .as_ref()
            .is_some_and(|config| config.reusable(&current, context.epoch(), requested, latency))
        {
            return Ok(false);
        }
        let maximum = context.device().limits().max_texture_dimension_2d;
        let caps = self.handle.native().get_capabilities(context.adapter());
        let mut config = configuration(
            &caps,
            extent,
            requested,
            maximum,
            cfg!(target_family = "wasm"),
            context.adapter().get_downlevel_capabilities().flags,
        )
        .ok_or(SurfaceError::Unsupported)?;
        context.check_device_health(&owner)?;
        config.desired_maximum_frame_latency = latency;
        self.handle.native().configure(context.device(), &config);
        self.configured = Some(Box::new(ConfiguredSurface {
            latency,
            binding: current.stamp.binding,
            epoch: context.epoch(),
            extent,
            requested,
            format: surface_view_format(&config),
            present_mode: config.present_mode,
        }));
        Ok(true)
    }

    /// Acquires a frame that must be presented or dropped before releasing its surface.
    ///
    /// ```compile_fail
    /// use nara_render_core::gpu::GpuContext;
    /// use nara_render_host::{DesktopSurface, SurfaceAcquisition};
    ///
    /// fn release_while_acquired(mut surface: DesktopSurface, gpu: &GpuContext) {
    ///     if let Ok(SurfaceAcquisition::Ready(frame)) = surface.acquire(gpu) {
    ///         surface.release().unwrap();
    ///         drop(frame);
    ///     }
    /// }
    /// ```
    pub fn acquire(
        &mut self,
        context: &GpuContext,
    ) -> Result<SurfaceAcquisition<'_>, SurfaceError> {
        let _operation = self.lease.lock_operations();
        let Some((current, owner)) = acquisition_boundary(context.callbacks(), &self.lease)? else {
            return Ok(SurfaceAcquisition::Skipped);
        };
        acquire_with_boundary(
            self.handle.native(),
            &self.lease,
            &mut self.configured,
            &mut self.next_presentation_sequence,
            context,
            (current, &owner),
            #[cfg(feature = "gpu-resource-stats")]
            &mut 0,
        )
    }

    pub(crate) fn acquire_owned(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        expected: nara_window::backend::WindowSurfaceStamp,
        #[cfg(feature = "gpu-resource-stats")] wait_ns: &mut u64,
    ) -> Result<SurfaceAcquisition<'_>, SurfaceError> {
        let _operation = self.lease.lock_operations();
        let Some(current) = self.lease.ready().filter(|c| c.stamp == expected) else {
            return Ok(SurfaceAcquisition::Skipped);
        };
        owner.check_live()?;
        acquire_with_boundary(
            self.handle.native(),
            &self.lease,
            &mut self.configured,
            &mut self.next_presentation_sequence,
            context,
            (current, owner),
            #[cfg(feature = "gpu-resource-stats")]
            wait_ns,
        )
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn resume_frame(&mut self, image: AcquiredImage) -> SurfaceFrame<'_> {
        SurfaceFrame {
            configured: &mut self.configured,
            image,
        }
    }

    pub fn invalidate(&mut self) {
        self.configured = None;
        self.lease.invalidate_presentation();
    }

    #[cfg(all(test, feature = "winit", not(target_family = "wasm")))]
    pub(crate) fn probe_permit(&self, gpu: &GpuContext) -> nara_window::PresentationPermit {
        self.lease
            .acquire_permit(self.lease.ready().unwrap().stamp, gpu.epoch().nonzero())
            .unwrap()
    }

    /// The owned source inside the WGPU surface acknowledges physical release on
    /// drop. Only verify the lease after that destructor has completed.
    pub fn release(self) -> Result<(), WindowTargetError> {
        let Self { handle, lease, .. } = self;
        drop(handle);
        Arc::try_unwrap(lease)
            .map_err(|_| WindowTargetError::SurfaceOwnerStillActive {
                window_id: self.window,
            })?
            .confirm_owner_dropped()
    }
}

#[cfg(feature = "gpu-resource-stats")]
fn measure_wait<T>(
    wait_ns: &mut u64,
    mut now: impl FnMut() -> bevy_platform::time::Instant,
    operation: impl FnOnce() -> T,
) -> T {
    let start = now();
    let result = operation();
    *wait_ns += now().duration_since(start).as_nanos() as u64;
    result
}

#[cfg(feature = "gpu-resource-stats")]
#[test]
fn multi_window_wait_counts_timeout_success_and_presentation_once() {
    let start = bevy_platform::time::Instant::now();
    let mut ticks = [0, 11, 20, 27, 30, 33].into_iter();
    let mut now = || start + std::time::Duration::from_nanos(ticks.next().unwrap());
    let mut frame_wait = 0;
    let acquired: Vec<_> = [
        Err(wgpu::CurrentSurfaceTexture::Timeout),
        Ok(WindowId::new(2)),
    ]
    .into_iter()
    .filter_map(|result| measure_wait(&mut frame_wait, &mut now, || result).ok())
    .collect();
    assert_eq!(acquired, [WindowId::new(2)]);
    assert_eq!(frame_wait, 18);
    for _ in acquired {
        measure_wait(&mut frame_wait, &mut now, || ());
    }
    assert_eq!(frame_wait, 21);
}

fn take_presentation_sequence(next: &mut u64) -> u64 {
    // MAX is usable. A wrapped sequence can only present in a newer frame
    // or epoch, as enforced by PresentationOwner::consume.
    let current = *next;
    *next = current.checked_add(1).unwrap_or(1);
    current
}

#[test]
fn replacement_surface_can_allocate_the_last_sequence_and_continue() {
    let mut next = u64::MAX;
    assert_eq!(take_presentation_sequence(&mut next), u64::MAX);
    assert_eq!(take_presentation_sequence(&mut next), 1);
}

fn acquire_with_boundary<'surface>(
    handle: &'surface wgpu::Surface<'static>,
    lease: &Arc<WindowSurfaceLease>,
    configured_slot: &'surface mut Option<Box<ConfiguredSurface>>,
    next_presentation_sequence: &mut u64,
    context: &GpuContext,
    (current, owner): (WindowSurfaceLifecycle, &GpuBoundary<'_>),
    #[cfg(feature = "gpu-resource-stats")] wait_ns: &mut u64,
) -> Result<SurfaceAcquisition<'surface>, SurfaceError> {
    use wgpu::CurrentSurfaceTexture;

    let Some(_) = configured_slot
        .as_ref()
        .filter(|config| config.matches(&current, context.epoch()))
    else {
        return Ok(SurfaceAcquisition::Reconfigure);
    };
    context.check_device_health(owner)?;
    // Charge the frame before classifying the result, including failed windows.
    #[cfg(feature = "gpu-resource-stats")]
    let acquired = measure_wait(wait_ns, bevy_platform::time::Instant::now, || {
        handle.get_current_texture()
    });
    #[cfg(not(feature = "gpu-resource-stats"))]
    let acquired = handle.get_current_texture();
    let texture = match acquired {
        CurrentSurfaceTexture::Success(texture) => texture,
        CurrentSurfaceTexture::Suboptimal(texture) => {
            *configured_slot = None;
            lease.invalidate_presentation();
            drop(texture);
            return Ok(SurfaceAcquisition::Reconfigure);
        }
        CurrentSurfaceTexture::Timeout => return Ok(SurfaceAcquisition::Retry),
        CurrentSurfaceTexture::Occluded => return Ok(transient_occlusion(lease)),
        CurrentSurfaceTexture::Outdated => {
            *configured_slot = None;
            lease.invalidate_presentation();
            return Ok(SurfaceAcquisition::Reconfigure);
        }
        CurrentSurfaceTexture::Lost => {
            *configured_slot = None;
            lease.invalidate_presentation();
            return Ok(SurfaceAcquisition::Lost);
        }
        CurrentSurfaceTexture::Validation => return Err(SurfaceError::Validation),
    };
    let slot = SwapchainSlot::acquire(configured_slot)?;
    let presentation_sequence = take_presentation_sequence(next_presentation_sequence);
    let permit = lease
        .acquire_permit(current.stamp, context.epoch().nonzero())
        .ok_or(SurfaceError::Validation)?;
    Ok(SurfaceAcquisition::Ready(SurfaceFrame {
        configured: configured_slot,
        image: AcquiredImage {
            texture,
            presentation_sequence,
            slot,
            acquisition: Acquisition {
                lease: lease.clone(),
                permit,
            },
            _image: owner.track_surface_image(),
        },
    }))
}

pub(crate) fn transient_occlusion(lease: &WindowSurfaceLease) -> SurfaceAcquisition<'static> {
    lease.invalidate_presentation();
    SurfaceAcquisition::Occluded
}

pub(crate) fn configuration_boundary<'hub>(
    hub: &'hub GpuCallbackHub,
    lease: &WindowSurfaceLease,
) -> Result<Option<(WindowSurfaceLifecycle, GpuBoundary<'hub>)>, WgpuRenderError> {
    let Some((current, owner)) = acquisition_boundary(hub, lease)? else {
        return Ok(None);
    };
    owner.require_no_surface_images()?;
    Ok(Some((current, owner)))
}

pub(crate) fn acquisition_boundary<'hub>(
    hub: &'hub GpuCallbackHub,
    lease: &WindowSurfaceLease,
) -> Result<Option<(WindowSurfaceLifecycle, GpuBoundary<'hub>)>, WgpuRenderError> {
    if lease.ready().is_none() {
        return Ok(None);
    }
    let owner = hub.owner()?;
    owner.check_live()?;
    Ok(lease.ready().map(|current| (current, owner)))
}

fn surface_view_format(config: &wgpu::SurfaceConfiguration) -> wgpu::TextureFormat {
    config
        .view_formats
        .first()
        .copied()
        .unwrap_or(config.format)
}

fn configuration(
    caps: &wgpu::SurfaceCapabilities,
    extent: Extent2d,
    requested: PresentMode,
    maximum: u32,
    browser: bool,
    flags: wgpu::DownlevelFlags,
) -> Option<wgpu::SurfaceConfiguration> {
    if extent.is_empty() || extent.width > maximum || extent.height > maximum {
        return None;
    }
    let format = caps
        .formats
        .iter()
        .copied()
        .find(wgpu::TextureFormat::has_srgb_suffix)
        .or_else(|| caps.formats.first().copied())?;
    let first_mode = *caps.present_modes.first()?;
    let requested = match requested {
        PresentMode::AutoVsync => wgpu::PresentMode::AutoVsync,
        PresentMode::AutoNoVsync => wgpu::PresentMode::AutoNoVsync,
        PresentMode::Fifo => wgpu::PresentMode::Fifo,
        PresentMode::Immediate => wgpu::PresentMode::Immediate,
        PresentMode::Mailbox => wgpu::PresentMode::Mailbox,
    };
    let present_mode = if browser {
        wgpu::PresentMode::Fifo
    } else if matches!(
        requested,
        wgpu::PresentMode::AutoVsync | wgpu::PresentMode::AutoNoVsync
    ) || caps.present_modes.contains(&requested)
    {
        requested
    } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else {
        first_mode
    };
    Some(wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width: extent.width,
        height: extent.height,
        desired_maximum_frame_latency: nara_render_settings::FramePacingConfig::default()
            .effective_limit(),
        present_mode,
        alpha_mode: wgpu::CompositeAlphaMode::Auto,
        view_formats: if flags.contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS)
            && format != format.add_srgb_suffix()
        {
            vec![format.add_srgb_suffix()]
        } else {
            vec![]
        },
    })
}

#[cfg(test)]
#[path = "../tests/unit/surface.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/recovery_model.rs"]
mod recovery_model;
