use std::{
    collections::{HashMap, HashSet},
    sync::{Weak, atomic::AtomicBool},
};

use crate::graph::topological_order;

use super::*;

/// A consumer reads a texture produced by an earlier target in the same submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTargetDependency {
    pub producer: Handle<RenderImage2d>,
    pub consumer: RenderTarget,
}

static NEXT_IMAGE_REGISTRATION: AtomicU64 = AtomicU64::new(1);

/// The lifetime of one registered image descriptor. Capturing a frame does not keep it live.
#[derive(Debug, Clone)]
pub struct RenderImageRegistration {
    generation: u64,
    live: Weak<AtomicBool>,
    epoch_unavailable: Option<Weak<AtomicBool>>,
}

impl RenderImageRegistration {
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
            live: Arc::downgrade(&live),
            epoch_unavailable: None,
        };
        Self {
            packet,
            registration,
            live,
        }
    }

    fn retire(&self) {
        self.live.store(false, Ordering::Release);
    }
}

impl PartialEq for RegisteredImage {
    fn eq(&self, other: &Self) -> bool {
        self.packet == other.packet && self.registration == other.registration
    }
}

impl Eq for RegisteredImage {}

/// Offscreen destinations and same-frame sampling dependencies owned by the game.
/// Register a destination before extraction to let cameras use its physical extent.
/// Copies retain the captured descriptors and share the lifetime of each registration.
#[derive(Debug, Default, Clone, PartialEq, Eq, nara_ecs::Resource)]
pub struct RenderImageTargets {
    images: Vec<RegisteredImage>,
    dependencies: Vec<RenderTargetDependency>,
    retained: Vec<Handle<RenderImage2d>>,
}

impl RenderImageTargets {
    /// Registers an image or changes the extent of an existing image handle.
    pub fn insert(&mut self, image: RenderImagePacket) {
        if let Some(previous) = self
            .images
            .iter_mut()
            .find(|entry| entry.packet.image() == image.image())
        {
            if previous.packet != image || !previous.registration.is_live() {
                previous.retire();
                *previous = RegisteredImage::new(image);
                self.retained.retain(|existing| *existing != image.image());
            }
        } else {
            self.images.push(RegisteredImage::new(image));
        }
    }

    pub fn get(&self, image: Handle<RenderImage2d>) -> Option<RenderImagePacket> {
        self.images
            .iter()
            .find(|entry| entry.packet.image() == image)
            .map(|entry| entry.packet)
    }

    #[must_use]
    pub fn registration(&self, packet: RenderImagePacket) -> Option<RenderImageRegistration> {
        self.images
            .iter()
            .find(|entry| entry.packet == packet)
            .map(|entry| entry.registration.clone())
    }

    /// Marks a registered image target as temporarily retained across skipped frames
    /// (for example cadence-throttled planar reflections) so per-target GPU caches stay warm.
    pub fn retain_target(&mut self, image: Handle<RenderImage2d>) {
        if self
            .images
            .iter()
            .any(|entry| entry.packet.image() == image && entry.registration.is_live())
            && !self.retained.contains(&image)
        {
            self.retained.push(image);
        }
    }

    /// Clears a temporary cross-frame retention mark so normal retirement applies.
    pub fn release_retained_target(&mut self, image: Handle<RenderImage2d>) {
        self.retained.retain(|existing| *existing != image);
    }

    /// Returns whether `target` is a live registered image currently retained across a skipped frame.
    #[must_use]
    pub fn is_retained_target(&self, target: RenderTarget) -> bool {
        let RenderTarget::Image(image) = target else {
            return false;
        };
        self.retained.contains(&image)
            && self
                .images
                .iter()
                .any(|entry| entry.packet.image() == image && entry.registration.is_live())
    }

    /// Removes an image and its incoming and outgoing dependencies.
    pub fn remove(&mut self, image: Handle<RenderImage2d>) {
        if let Some(index) = self
            .images
            .iter()
            .position(|entry| entry.packet.image() == image)
        {
            self.images.remove(index).retire();
        }
        self.retained.retain(|existing| *existing != image);
        self.dependencies.retain(|dependency| {
            dependency.producer != image && dependency.consumer != RenderTarget::Image(image)
        });
    }

    pub fn add_dependency(&mut self, dependency: RenderTargetDependency) {
        if !self.dependencies.contains(&dependency) {
            self.dependencies.push(dependency);
        }
    }

    pub fn remove_dependency(&mut self, dependency: RenderTargetDependency) {
        self.dependencies.retain(|existing| *existing != dependency);
    }
}

/// Immutable destinations and their execution order for one render submission.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFrame(Vec<RenderFramePacket>);

impl RenderFrame {
    #[must_use]
    pub fn packets(&self) -> &[RenderFramePacket] {
        &self.0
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
            true,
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
            let draw_without_views = !targets.retained.contains(&entry.packet.image());
            self.add_image_with_registration(
                entry.packet,
                Some(entry.registration.clone()),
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
        let dependencies = self.dependencies.into_iter().map(|mut dependency| {
            dependency.consumer = dependency.consumer.canonical(self.primary);
            if !target_indices.contains_key(&dependency.consumer) {
                return Err(RenderFramePacketError::MissingTarget {
                    target: dependency.consumer,
                });
            }
            Ok(dependency)
        });
        let order = order_target_dependencies(packets.iter().flatten(), dependencies)?;
        Ok(RenderFrame(
            order
                .into_iter()
                .map(|(index, inputs)| {
                    packets[index]
                        .take()
                        .expect("each target occurs once in the order")
                        .with_explicit_image_inputs(inputs)
                })
                .collect(),
        ))
    }
}

/// Resolves both packet-declared and renderer-discovered reads using the same target graph.
pub fn order_target_dependencies<'a>(
    packets: impl Iterator<Item = &'a RenderFramePacket>,
    dependencies: impl IntoIterator<Item = Result<RenderTargetDependency, RenderFramePacketError>>,
) -> Result<Vec<(usize, Vec<RenderImagePacket>)>, RenderFramePacketError> {
    let packets: Vec<_> = packets.collect();
    let indices: HashMap<_, _> = packets
        .iter()
        .enumerate()
        .map(|(index, packet)| (packet.target.logical_id(), index))
        .collect();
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
        let target = RenderTarget::Image(dependency.producer);
        let &producer = indices
            .get(&target)
            .ok_or(RenderFramePacketError::MissingTarget { target })?;
        let Some(&consumer) = indices.get(&dependency.consumer) else {
            // A declared window may be suspended or have no active views.
            continue;
        };
        let RenderFrameTarget::Image(image) = packets[producer].target else {
            unreachable!("a producer always names an image target");
        };
        if !inputs[consumer].contains(&image) {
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
