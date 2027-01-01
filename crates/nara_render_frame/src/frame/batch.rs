use std::{
    collections::{HashMap, HashSet},
    sync::{Weak, atomic::AtomicBool},
};

use crate::graph::topological_order;

use super::*;

/// A consumer reads a texture produced by an earlier target in the same submission.
#[derive(Hash, Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTargetDependency {
    pub producer: Handle<RenderImage2d>,
    pub consumer: RenderTarget,
}

static NEXT_IMAGE_REGISTRATION: AtomicU64 = AtomicU64::new(1);

/// The lifetime of one registered image descriptor. Capturing a frame does not keep it live.
#[derive(Debug, Clone)]
pub struct RenderImageRegistration {
    generation: u64,
    managed: bool,
    live: Weak<AtomicBool>,
    epoch_unavailable: Option<Weak<AtomicBool>>,
}

impl RenderImageRegistration {
    #[must_use]
    pub const fn requires_registry(&self) -> bool {
        self.managed
    }
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        if self.epoch_unavailable.as_ref().is_some_and(|unavailable| {
            unavailable
                .upgrade()
                .is_none_or(|signal| signal.load(Ordering::Acquire))
        }) {
            return false;
        }
        self.live
            .upgrade()
            .is_some_and(|live| live.load(Ordering::Acquire))
    }

    /// Retires this registration copy once `unavailable` is signaled or dropped.
    pub fn bind_presentation_to_epoch(&mut self, unavailable: &Arc<AtomicBool>) {
        self.epoch_unavailable = Some(Arc::downgrade(unavailable));
    }
}

impl PartialEq for RenderImageRegistration {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
    }
}

#[derive(Debug, Clone)]
struct RegisteredImage {
    packet: RenderImagePacket,
    registration: RenderImageRegistration,
    state: ImageTargetState,
    live: Arc<AtomicBool>,
}

impl RegisteredImage {
    fn new(packet: RenderImagePacket) -> Self {
        let generation = NEXT_IMAGE_REGISTRATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("image registration generations exhausted");
        let live = Arc::new(AtomicBool::new(true));
        let registration = RenderImageRegistration {
            generation,
            managed: false,
            live: Arc::downgrade(&live),
            epoch_unavailable: None,
        };
        Self {
            packet,
            registration,
            state: ImageTargetState::Active,
            live,
        }
    }

    fn retire(&self) {
        self.live.store(false, Ordering::Release);
    }
}

impl PartialEq for RegisteredImage {
    fn eq(&self, other: &Self) -> bool {
        self.packet == other.packet
            && self.registration == other.registration
            && self.state == other.state
    }
}

impl Eq for RegisteredImage {}

/// Scheduling for a registered image. Only active images clear when no camera draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageTargetState {
    Active,
    Retained,
    Dormant,
    Removed,
}

/// Offscreen destinations and same-frame sampling dependencies owned by the game.
/// Register a destination before extraction to let cameras use its physical extent.
/// Copies retain the captured descriptors and share the lifetime of each registration.
#[derive(Debug, Default, Clone, PartialEq, Eq, nara_ecs::Resource)]
#[component(on_insert = attach_registry, on_discard = retire_registry, on_remove = retire_registry)]
pub struct RenderImageTargets {
    managed: bool,
    images: Vec<RegisteredImage>,
    dependencies: Vec<RenderTargetDependency>,
    indices: HashMap<Handle<RenderImage2d>, usize>,
    edges: HashSet<RenderTargetDependency>,
}

use nara_ecs::bevy_ecs::{lifecycle::HookContext, world::DeferredWorld};

fn attach_registry(mut world: DeferredWorld<'_>, context: HookContext) {
    let mut targets = world.get_mut::<RenderImageTargets>(context.entity).unwrap();
    let transferred = targets.managed;
    targets.managed = true;
    for entry in &mut targets.images {
        if (transferred || !entry.registration.is_live())
            && entry.state != ImageTargetState::Dormant
        {
            let state = entry.state;
            *entry = RegisteredImage::new(entry.packet);
            entry.state = state;
        }
    }
}

fn retire_registry(world: DeferredWorld<'_>, context: HookContext) {
    for entry in &world
        .get::<RenderImageTargets>(context.entity)
        .unwrap()
        .images
    {
        entry.retire();
    }
}

impl RenderImageTargets {
    /// Registers an image or changes the extent of an existing image handle.
    pub fn insert(&mut self, image: RenderImagePacket) {
        if let Some(&index) = self.indices.get(&image.image()) {
            let previous = &mut self.images[index];
            if previous.packet != image || !previous.registration.is_live() {
                previous.retire();
                *previous = RegisteredImage::new(image);
            }
        } else {
            self.indices.insert(image.image(), self.images.len());
            self.images.push(RegisteredImage::new(image));
        }
    }

    pub fn get(&self, image: Handle<RenderImage2d>) -> Option<RenderImagePacket> {
        self.indices.get(&image).map(|&i| self.images[i].packet)
    }

    pub(crate) fn extents(
        &self,
    ) -> impl Iterator<Item = (nara_asset_core::AssetHandleId, Extent2d)> + '_ {
        self.images
            .iter()
            .map(|entry| (entry.packet.image().id(), entry.packet.extent()))
    }

    #[must_use]
    pub fn registration(&self, packet: RenderImagePacket) -> Option<RenderImageRegistration> {
        let entry = &self.images[*self.indices.get(&packet.image())?];
        (entry.packet == packet).then(|| RenderImageRegistration {
            managed: self.managed,
            ..entry.registration.clone()
        })
    }

    #[must_use]
    pub fn accepts(
        &self,
        packet: RenderImagePacket,
        captured: Option<&RenderImageRegistration>,
    ) -> bool {
        match captured {
            Some(registration) => {
                registration.is_live() && self.registration(packet).as_ref() == Some(registration)
            }
            None => self.get(packet.image()).is_none(),
        }
    }

    #[must_use]
    pub fn state(&self, image: Handle<RenderImage2d>) -> ImageTargetState {
        self.indices
            .get(&image)
            .map_or(ImageTargetState::Removed, |&index| self.images[index].state)
    }

    /// Retained images keep their GPU caches. Dormant images keep only their registration.
    /// Reactivating a removed target requires a fresh registration via insert.
    /// Transitioning a dead or dormant registration directly to `Retained` is ignored;
    /// reactivate via `Active` first so its registration is live.
    pub fn set_state(&mut self, image: Handle<RenderImage2d>, state: ImageTargetState) {
        if state == ImageTargetState::Removed {
            self.remove(image);
        } else if let Some(&index) = self.indices.get(&image) {
            let entry = &mut self.images[index];
            match state {
                ImageTargetState::Dormant => {
                    entry.retire();
                    entry.state = ImageTargetState::Dormant;
                }
                ImageTargetState::Active => {
                    if !entry.registration.is_live() {
                        *entry = RegisteredImage::new(entry.packet);
                    }
                    entry.state = ImageTargetState::Active;
                }
                ImageTargetState::Retained => {
                    if entry.registration.is_live() {
                        entry.state = ImageTargetState::Retained;
                    }
                }
                ImageTargetState::Removed => unreachable!(),
            }
        }
    }

    pub fn retain_target(&mut self, image: Handle<RenderImage2d>) {
        self.set_state(image, ImageTargetState::Retained);
    }
    pub fn release_retained_target(&mut self, image: Handle<RenderImage2d>) {
        if self.state(image) == ImageTargetState::Retained {
            self.set_state(image, ImageTargetState::Active);
        }
    }

    #[must_use]
    pub fn is_retained_target(&self, target: RenderTarget) -> bool {
        let RenderTarget::Image(image) = target else {
            return false;
        };
        self.indices.get(&image).is_some_and(|&index| {
            let entry = &self.images[index];
            entry.state == ImageTargetState::Retained && entry.registration.is_live()
        })
    }

    /// Removes an image and its incoming and outgoing dependencies.
    pub fn remove(&mut self, image: Handle<RenderImage2d>) {
        if let Some(index) = self.indices.remove(&image) {
            self.images.remove(index).retire();
            for (i, entry) in self.images.iter().enumerate().skip(index) {
                self.indices.insert(entry.packet.image(), i);
            }
        }
        self.dependencies.retain(|dependency| {
            let keep =
                dependency.producer != image && dependency.consumer != RenderTarget::Image(image);
            if !keep {
                self.edges.remove(dependency);
            }
            keep
        });
    }

    #[must_use]
    pub fn has_dependents(&self, image: Handle<RenderImage2d>) -> bool {
        self.dependencies
            .iter()
            .any(|dependency| dependency.producer == image)
    }

    pub fn add_dependency(&mut self, dependency: RenderTargetDependency) {
        if self.edges.insert(dependency) {
            self.dependencies.push(dependency);
        }
    }

    pub fn remove_dependency(&mut self, dependency: RenderTargetDependency) {
        if self.edges.remove(&dependency) {
            self.dependencies.retain(|existing| *existing != dependency);
        }
    }
}

/// Immutable destinations and their execution order for one render submission.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFrame {
    packets: Vec<RenderFramePacket>,
    indices: HashMap<RenderTarget, usize>,
}

impl RenderFrame {
    #[must_use]
    pub fn packets(&self) -> &[RenderFramePacket] {
        &self.packets
    }
    /// Lookup in submission order after skipped destinations have been removed.
    pub fn packet(&self, target: RenderTarget) -> Option<&RenderFramePacket> {
        self.packet_index(target).map(|index| &self.packets[index])
    }

    /// Dense slot for parallel per-destination arrays in this submission.
    pub fn packet_index(&self, target: RenderTarget) -> Option<usize> {
        self.indices.get(&target).copied()
    }
    /// Replaces the physical destination after resolving window cameras and dependencies.
    pub fn with_window_backing(
        mut self,
        window: WindowId,
        image: RenderImagePacket,
    ) -> Result<Self, RenderFramePacketError> {
        let target = RenderTarget::Window(window);
        let index = self
            .indices
            .remove(&target)
            .ok_or(RenderFramePacketError::MissingTarget { target })?;
        let target = RenderTarget::Image(image.image());
        if self.indices.insert(target, index).is_some() {
            return Err(RenderFramePacketError::DuplicateTarget { target });
        }
        self.packets[index] = self.packets[index].with_window_backing(image)?;
        Ok(self)
    }
}

/// Routes a shared extraction to explicit physical targets and checks texture dependencies.
pub struct RenderFrameBuilder<'a> {
    source: RenderFrameSourceGeneration,
    index: u64,
    views: &'a ExtractedViews,
    primary: Option<WindowId>,
    targets: Vec<Destination>,
    dependencies: Vec<RenderTargetDependency>,
}

struct Destination {
    target: RenderFrameTarget,
    image_registration: Option<RenderImageRegistration>,
    world_canvas: Option<WorldCanvas>,
    draw_without_views: bool,
}

impl<'a> RenderFrameBuilder<'a> {
    pub fn new(source: RenderFrameSourceGeneration, index: u64, views: &'a ExtractedViews) -> Self {
        Self {
            source,
            index,
            views,
            primary: None,
            targets: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    pub fn primary_window(&mut self, window: Option<WindowId>) {
        self.primary = window;
    }

    pub fn add_window(&mut self, window: &Window, draw_without_views: bool) {
        self.targets.push(Destination {
            target: RenderFrameTarget::Window(RenderWindowPacket {
                id: window.id,
                resolution: window.resolution,
                present_mode: window.present_mode,
            }),
            image_registration: None,
            world_canvas: self.views.world_canvas(),
            draw_without_views,
        });
    }

    pub fn add_image(&mut self, image: RenderImagePacket) {
        self.add_image_with_registration(
            image,
            self.views.image_targets().registration(image),
            !matches!(
                self.views.image_targets().state(image.image()),
                ImageTargetState::Dormant | ImageTargetState::Retained
            ),
        );
    }

    fn add_image_with_registration(
        &mut self,
        image: RenderImagePacket,
        image_registration: Option<RenderImageRegistration>,
        draw_without_views: bool,
    ) {
        self.targets.push(Destination {
            target: RenderFrameTarget::Image(image),
            image_registration,
            world_canvas: None,
            draw_without_views,
        });
    }

    pub fn add_dependency(&mut self, dependency: RenderTargetDependency) {
        self.dependencies.push(dependency);
    }

    /// Adds the game's registered image targets and sampling dependencies.
    pub fn add_image_targets(&mut self, targets: &RenderImageTargets) {
        for entry in &targets.images {
            let draw_without_views = entry.state == ImageTargetState::Active;
            self.add_image_with_registration(
                entry.packet,
                targets.registration(entry.packet),
                draw_without_views,
            );
        }
        self.dependencies.extend_from_slice(&targets.dependencies);
    }

    pub fn build(self) -> Result<RenderFrame, RenderFramePacketError> {
        let mut target_indices = HashMap::with_capacity(self.targets.len());
        for (index, target) in self.targets.iter().enumerate() {
            let target = target.target.logical_id();
            if target_indices.insert(target, index).is_some() {
                return Err(RenderFramePacketError::DuplicateTarget { target });
            }
        }
        let mut grouped_views: Vec<(Vec<ExtractedView>, Vec<usize>)> = (0..self.targets.len())
            .map(|_| Default::default())
            .collect();
        let mut ids = HashSet::with_capacity(self.views.len());
        for (index, &view) in self.views.as_slice().iter().enumerate() {
            if !ids.insert(view.id) {
                return Err(RenderFramePacketError::DuplicateViewId { id: view.id });
            }
            let target = view.target.canonical(self.primary);
            let Some(&target_index) = target_indices.get(&target) else {
                return Err(RenderFramePacketError::MissingTarget { target });
            };
            grouped_views[target_index].0.push(view);
            grouped_views[target_index].1.push(index);
        }

        let overrides = self.views.overrides.attempt();
        let mut packets = Vec::with_capacity(self.targets.len());
        for (destination, (views, extraction_indices)) in
            self.targets.into_iter().zip(grouped_views)
        {
            let target = destination.target;
            if target.extent().is_empty() || views.is_empty() && !destination.draw_without_views {
                continue;
            }
            validate_views(&views)?;
            let canvas = if views.is_empty() {
                None
            } else {
                destination.world_canvas
            };
            let world_canvas = validate_geometry(target, canvas, &views)?;
            let logical_target = target.logical_id();
            packets.push(Some(RenderFramePacket {
                overrides: overrides.clone(),
                source_generation: self.source,
                frame_index: self.index,
                submission_id: None,
                target,
                image_registration: destination.image_registration,
                presentation_epoch: None,
                logical_target,
                adapted_from_window: None,
                views: views.into(),
                extraction_indices: Some(extraction_indices.into()),
                image_inputs: Arc::default(),
                explicit_image_inputs: Arc::default(),
                image_input_packets: Arc::default(),
                recorded_images: RecordedFrameImages::default(),
                world_canvas,
                captured_time: self.views.captured_time(),
                fallback_virtual_time: None,
                world_origin_offset: self.views.world_origin_offset,
            }));
        }
        let mut dependencies = self.dependencies;
        for dependency in &mut dependencies {
            dependency.consumer = dependency.consumer.canonical(self.primary);
            for target in [
                RenderTarget::Image(dependency.producer),
                dependency.consumer,
            ] {
                if !target_indices.contains_key(&target) {
                    return Err(RenderFramePacketError::MissingTarget { target });
                }
            }
        }
        let order = order_indexed(
            packets.iter().flatten(),
            dependencies.into_iter().map(Ok),
            &mut target_indices,
        )?;
        let packets = order
            .into_iter()
            .enumerate()
            .map(|(position, (index, inputs))| {
                let packet = packets[index]
                    .take()
                    .expect("each target occurs once in the order");
                target_indices.insert(packet.target.logical_id(), position);
                packet.with_explicit_image_inputs(inputs)
            })
            .collect();
        Ok(RenderFrame {
            packets,
            indices: target_indices,
        })
    }
}

/// Resolves both packet-declared and renderer-discovered reads using the same target graph.
pub fn order_target_dependencies<'a>(
    packets: impl Iterator<Item = &'a RenderFramePacket>,
    dependencies: impl IntoIterator<Item = Result<RenderTargetDependency, RenderFramePacketError>>,
) -> Result<Vec<(usize, Vec<RenderImagePacket>)>, RenderFramePacketError> {
    order_indexed(packets, dependencies, &mut HashMap::new())
}

fn order_indexed<'a>(
    packets: impl Iterator<Item = &'a RenderFramePacket>,
    dependencies: impl IntoIterator<Item = Result<RenderTargetDependency, RenderFramePacketError>>,
    indices: &mut HashMap<RenderTarget, usize>,
) -> Result<Vec<(usize, Vec<RenderImagePacket>)>, RenderFramePacketError> {
    // Compact away suspended destinations using the builder's original allocation.
    indices.clear();
    let packets: Vec<_> = packets
        .enumerate()
        .map(|(index, packet)| {
            indices.insert(packet.target.logical_id(), index);
            packet
        })
        .collect();
    let mut edges = HashSet::new();
    let mut successors = vec![Vec::new(); packets.len()];
    let mut inputs = vec![Vec::new(); packets.len()];
    let declared = packets.iter().flat_map(|packet| {
        let consumer = packet.target.logical_id();
        packet
            .image_inputs()
            .iter()
            .map(move |&producer| Ok(RenderTargetDependency { producer, consumer }))
    });
    for dependency in declared.chain(dependencies) {
        let dependency = dependency?;
        let Some(&consumer) = indices.get(&dependency.consumer) else {
            // A declared window may be suspended or have no active views.
            continue;
        };
        let target = RenderTarget::Image(dependency.producer);
        let &producer = indices
            .get(&target)
            .ok_or(RenderFramePacketError::MissingTarget { target })?;
        let RenderFrameTarget::Image(image) = packets[producer].target else {
            unreachable!("a producer always names an image target");
        };
        if edges.insert((consumer, producer)) {
            inputs[consumer].push(image);
            successors[producer].push(consumer);
        }
    }
    let order =
        topological_order(&successors, inputs.iter().map(Vec::len).collect()).map_err(|cycle| {
            RenderFramePacketError::TargetCycle {
                targets: cycle
                    .into_iter()
                    .map(|index| packets[index].target.logical_id())
                    .collect(),
            }
        })?;
    Ok(order
        .into_iter()
        .map(|index| (index, std::mem::take(&mut inputs[index])))
        .collect())
}

#[cfg(test)]
#[path = "../../tests/unit/frame/batch.rs"]
mod tests;
