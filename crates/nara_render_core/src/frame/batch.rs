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
    #[cfg(feature = "wgpu")]
    epoch_unavailable: Option<Weak<AtomicBool>>,
}

impl RenderImageRegistration {
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        #[cfg(feature = "wgpu")]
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

    #[cfg(feature = "wgpu")]
    pub(crate) fn bind_presentation_to_epoch(&mut self, unavailable: &Arc<AtomicBool>) {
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
            #[cfg(feature = "wgpu")]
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

    pub(crate) fn registration(
        &self,
        packet: RenderImagePacket,
    ) -> Option<RenderImageRegistration> {
        self.images
            .iter()
            .find(|entry| entry.packet == packet)
            .map(|entry| entry.registration.clone())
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
        self.dependencies.retain(|dependency| {
            dependency.producer != image && dependency.consumer != RenderTarget::Image(image)
        });
    }

    pub fn add_dependency(&mut self, dependency: RenderTargetDependency) {
        if !self.dependencies.contains(&dependency) {
            self.dependencies.push(dependency);
        }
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
        self.add_image_with_registration(image, self.views.image_targets().registration(image));
    }

    fn add_image_with_registration(
        &mut self,
        image: RenderImagePacket,
        image_registration: Option<RenderImageRegistration>,
    ) {
        self.targets.push(Destination {
            target: RenderFrameTarget::Image(image),
            image_registration,
            world_canvas: None,
            draw_without_views: true,
        });
    }

    pub fn add_dependency(&mut self, dependency: RenderTargetDependency) {
        self.dependencies.push(dependency);
    }

    /// Adds the game's registered image targets and sampling dependencies.
    pub fn add_image_targets(&mut self, targets: &RenderImageTargets) {
        for entry in &targets.images {
            self.add_image_with_registration(entry.packet, Some(entry.registration.clone()));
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
                source_generation: self.source,
                frame_index: self.index,
                submission_id: None,
                target,
                image_registration: destination.image_registration,
                #[cfg(feature = "wgpu")]
                presentation_epoch: None,
                logical_target,
                adapted_from_window: None,
                views: views.into(),
                extraction_indices: Some(extraction_indices.into()),
                image_inputs: Arc::default(),
                explicit_image_inputs: Arc::default(),
                image_input_packets: Arc::default(),
                world_canvas,
                captured_time: self.views.captured_time(),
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
pub(crate) fn order_target_dependencies<'a>(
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
mod tests {
    use nara_core::{Color, Mat3};
    use nara_ecs::Entity;
    use nara_window::WindowResolution;

    use crate::{Extent2d, RenderViewId, ViewMapping2d, ViewportRect};

    use super::*;

    #[test]
    fn reinserting_an_image_retires_captured_registration_even_at_the_same_extent() {
        let mut images = RenderImageTargets::default();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(16, 16).unwrap(),
        )
        .unwrap();
        images.insert(image);
        let captured = images.clone();
        let views = ExtractedViews::default();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let build = |images: &RenderImageTargets| {
            let mut builder = RenderFrameBuilder::new(source, 1, &views);
            builder.add_image_targets(images);
            builder.build().unwrap().packets()[0].clone()
        };
        let previous = build(&captured);
        let registration = previous.image_registration().unwrap();
        assert!(registration.is_live());
        images.remove(image.image());
        images.insert(image);
        assert!(!registration.is_live());
        let current = build(&images);
        let current = current.image_registration().unwrap();
        assert!(current.is_live());
        assert!(current.generation() > registration.generation());
        assert!(!build(&captured).image_registration().unwrap().is_live());
    }

    #[cfg(feature = "wgpu")]
    #[test]
    fn image_presentation_loses_its_epoch_without_retiring_the_logical_registration() {
        let mut images = RenderImageTargets::default();
        let handle = RenderImage2d::allocate_handle().unwrap();
        let image = RenderImagePacket::new(handle, Extent2d::new(8, 8).unwrap()).unwrap();
        images.insert(image);
        let registration = images.registration(image).unwrap();
        let mut old = registration.clone();
        let old_epoch = Arc::new(AtomicBool::new(false));
        old.bind_presentation_to_epoch(&old_epoch);
        assert!(old.is_live());
        old_epoch.store(true, Ordering::Release);
        assert!(!old.is_live());
        assert!(registration.is_live());

        let new_epoch = Arc::new(AtomicBool::new(false));
        let mut new = images.registration(image).unwrap();
        new.bind_presentation_to_epoch(&new_epoch);
        assert_eq!(new.generation(), old.generation());
        assert!(new.is_live());
        drop(new_epoch);
        assert!(!new.is_live());
    }

    #[test]
    fn views_route_to_targets_and_dependencies_order_reverse_declarations() {
        let extent = Extent2d::new(32, 32).unwrap();
        let producer = RenderImage2d::allocate_handle().unwrap();
        let image = RenderImagePacket::new(producer, extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
        let mut window = Window::new("test", WindowResolution::new(32, 32));
        window.id = WindowId::new(7);
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let first = ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(first);
        views.push(ExtractedView {
            id: first.id.subview(1),
            target: RenderTarget::Image(producer),
            ..first
        });
        views.push(ExtractedView {
            id: first.id.subview(2),
            order: 1,
            load: ViewLoadOp::Load,
            ..first
        });
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            3,
            &views,
        );
        builder.primary_window(Some(window.id));
        builder.add_window(&window, false);
        builder.add_image(image);
        builder.add_dependency(RenderTargetDependency {
            producer,
            consumer: RenderTarget::PrimaryWindow,
        });
        let frame = builder.build().unwrap();
        let [offscreen, onscreen] = frame.packets() else {
            panic!("expected both destinations")
        };
        assert_eq!(offscreen.target(), RenderFrameTarget::Image(image));
        assert_eq!(onscreen.source_window(), Some(window.id));
        assert_eq!(onscreen.image_inputs(), [producer]);
        assert_eq!(onscreen.image_input(producer), Some(image));
        assert_eq!(offscreen.post_process_mode(), PostProcessMode::Disabled);
        assert_eq!(onscreen.post_process_mode(), PostProcessMode::Inherit);
        assert_eq!(onscreen.local_view_index(0), Some(0));
        assert_eq!(onscreen.local_view_index(1), None);
        assert_eq!(onscreen.local_view_index(2), Some(1));

        window.resolution = WindowResolution::new(0, 0);
        let mut suspended = RenderFrameBuilder::new(onscreen.source_generation(), 4, &views);
        suspended.primary_window(Some(window.id));
        suspended.add_window(&window, false);
        suspended.add_image(image);
        suspended.add_dependency(RenderTargetDependency {
            producer,
            consumer: RenderTarget::PrimaryWindow,
        });
        let frame = suspended.build().unwrap();
        assert_eq!(frame.packets().len(), 1);
        assert_eq!(frame.packets()[0].target(), RenderFrameTarget::Image(image));
    }

    #[test]
    fn rejects_cycles_and_undeclared_image_dependencies() {
        let views = ExtractedViews::default();
        let extent = Extent2d::new(1, 1).unwrap();
        let left = RenderImage2d::allocate_handle().unwrap();
        let right = RenderImage2d::allocate_handle().unwrap();
        let create = || {
            RenderFrameBuilder::new(
                RenderFrameSourceGeneration::try_acquire().unwrap(),
                1,
                &views,
            )
        };
        let mut builder = create();
        builder.add_image(RenderImagePacket::new(left, extent).unwrap());
        builder.add_dependency(RenderTargetDependency {
            producer: right,
            consumer: RenderTarget::Image(left),
        });
        assert_eq!(
            builder.build(),
            Err(RenderFramePacketError::MissingTarget {
                target: RenderTarget::Image(right)
            })
        );
        let mut builder = create();
        for image in [left, right] {
            builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        }
        builder.add_dependency(RenderTargetDependency {
            producer: left,
            consumer: RenderTarget::Image(right),
        });
        builder.add_dependency(RenderTargetDependency {
            producer: right,
            consumer: RenderTarget::Image(left),
        });
        assert_eq!(
            builder.build(),
            Err(RenderFramePacketError::TargetCycle {
                targets: vec![
                    RenderTarget::Image(left),
                    RenderTarget::Image(right),
                    RenderTarget::Image(left)
                ],
            })
        );
    }
}
