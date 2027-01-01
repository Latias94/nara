use std::collections::HashMap;

use nara_app::VirtualTime;
use nara_core::{Aabb3d, Affine3A, Mat3, Vec3};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewDimension};

use nara_scene::spatial::{Frustum, GlobalTransform, InheritedVisibility};

pub(crate) fn is_debug_view(world: &World, view: &ExtractedView) -> bool {
    use nara_render_data_3d::RenderDebugView3d;
    world
        .get::<RenderDebugView3d>(view.camera_entity)
        .is_some_and(|&mode| mode != RenderDebugView3d::None)
}

pub(crate) struct Surface<T> {
    pub(crate) origin_exempt: bool,
    pub(crate) entity: Entity,
    pub(crate) component: T,
    pub(crate) world_from_local: Affine3A,
    pub(crate) local_from_world: Affine3A,
}

impl<T> Surface<T> {
    pub(crate) fn new(entity: Entity, component: T, world_from_local: Affine3A) -> Option<Self> {
        let determinant = world_from_local.matrix3.determinant();
        if !world_from_local.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let local_from_world = world_from_local.inverse();
        local_from_world.is_finite().then_some(Self {
            origin_exempt: false,
            entity,
            component,
            world_from_local,
            local_from_world,
        })
    }

    pub(crate) fn local_eye(&self, eye: Vec3) -> [f64; 3] {
        let eye = eye.as_dvec3();
        let center = Vec3::from(self.world_from_local.translation).as_dvec3();
        (Mat3::from(self.local_from_world.matrix3).as_dmat3() * (eye - center)).to_array()
    }
}

type SurfaceQuery<T> = (
    Entity,
    nara_ecs::Ref<'static, T>,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

pub(crate) struct SurfaceExtraction<T: Component, S = T> {
    query: Option<(WorldId, QueryState<SurfaceQuery<T>>)>,
    pub(crate) surfaces: Vec<Surface<S>>,
    pub(crate) view_layers: HashMap<nara_render_core::RenderViewId, nara_render_3d::ViewVisibility>,
}

impl<T: Component, S> Default for SurfaceExtraction<T, S> {
    fn default() -> Self {
        Self {
            query: None,
            surfaces: Vec::new(),
            view_layers: HashMap::new(),
        }
    }
}

impl<T: Component + Clone> SurfaceExtraction<T> {
    pub(crate) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.capture_with(world, frames, |_, component| (*component).clone());
    }
}

impl<T: Component, S> SurfaceExtraction<T, S> {
    pub(crate) fn capture_with(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        mut snapshot: impl FnMut(Entity, nara_ecs::Ref<'_, T>) -> S,
    ) {
        self.view_layers.clear();
        self.view_layers.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        nara_render_3d::ViewVisibility::capture(world, view),
                    )
                }),
        );
        self.surfaces.clear();
        if self.view_layers.is_empty() {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if let Some((_, query)) = &self.query {
            self.surfaces.extend(query.iter_manual(world).filter_map(
                |(entity, component, transform, visibility)| {
                    visibility
                        .get()
                        .then(|| {
                            let pose = world
                                .get_resource::<nara_render_data::CameraPresentationPoses>()
                                .map_or_else(
                                    || transform.affine(),
                                    |poses| poses.resolve(entity, transform),
                                );
                            Surface::new(entity, snapshot(entity, component), pose).map(|mut s| {
                                s.origin_exempt =
                                    nara_scene::spatial::is_origin_exempt(world, entity);
                                s
                            })
                        })
                        .flatten()
                },
            ));
        }
    }
}

pub(crate) struct ComponentQuery<T: Component>(nara_ecs::CachedQuery<(Entity, &'static T)>);
impl<T: Component> Default for ComponentQuery<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<T: Component + Copy> ComponentQuery<T> {
    pub(crate) fn first_enabled(
        &mut self,
        world: &World,
        enabled: impl Fn(Entity, &T) -> bool,
    ) -> Option<(Entity, T)> {
        self.0
            .iter(world)
            .filter(|(e, t)| enabled(*e, t))
            .min_by_key(|(e, _)| e.index())
            .map(|(e, t)| (e, *t))
    }
}
pub(crate) fn virtual_elapsed(world: &World, frames: &[&RenderFramePacket]) -> f64 {
    frames
        .first()
        .and_then(|frame| frame.captured_time())
        .map(|time| time.virtual_time())
        .or_else(|| world.get_resource::<VirtualTime>().copied())
        .map_or(0.0, |time| time.elapsed_seconds())
}

pub(crate) fn camera_position(world: &World, view: &ExtractedView) -> Option<Vec3> {
    let mapping = view.mapping_3d()?;
    if let Some(eye) = mapping
        .camera_world_position()
        .filter(|eye| eye.is_finite())
    {
        return Some(eye);
    }
    let inverse = mapping.clip_to_world_matrix();
    let position = if let Some(projection) = mapping.view_to_clip_matrix() {
        (inverse * projection).w_axis
    } else if inverse.z_axis.w != 0.0 {
        // A perspective eye projects to the homogeneous direction of clip depth.
        inverse.z_axis
    } else {
        // For an affine mapping, the camera's depth along the center ray is ambiguous.
        // Prefer its ECS pose when it agrees with the captured center ray.
        if let Some(eye) = world
            .get::<GlobalTransform>(view.camera_entity)
            .map(|global| {
                world
                    .get_resource::<nara_render_data::CameraPresentationPoses>()
                    .map_or_else(
                        || global.affine(),
                        |poses| poses.resolve(view.camera_entity, global),
                    )
                    .translation
                    .into()
            })
            && mapping
                .project(eye)
                .is_some_and(|clip| clip.truncate().abs().max_element() <= 1.0e-4)
        {
            return Some(eye);
        }
        inverse.w_axis
    };
    let eye = position.truncate() / position.w;
    Some(if eye.is_finite() { eye } else { Vec3::ZERO })
}

/// Frame-local culling uses camera-relative coordinates to preserve small bounds at large origins.
pub(crate) struct SurfaceFrustum {
    clip: Frustum,
    origin: Vec3,
}

impl SurfaceFrustum {
    pub(crate) fn new(view: &ExtractedView) -> Option<Self> {
        let mapping = view.mapping_3d()?;
        let (matrix, origin) = mapping
            .relative_world_to_clip_matrix()
            .zip(mapping.camera_world_position())
            .unwrap_or_else(|| (mapping.world_to_clip_matrix(), Vec3::ZERO));
        Self::relative(matrix, origin)
    }

    pub(crate) fn relative(matrix: nara_core::Mat4, origin: Vec3) -> Option<Self> {
        Some(Self {
            clip: Frustum::from_clip_matrix(matrix)?,
            origin,
        })
    }

    pub(crate) fn intersects(&self, bounds: Aabb3d, mut transform: Affine3A, margin: f32) -> bool {
        transform.translation = (Vec3::from(transform.translation) - self.origin).into();
        bounds
            .transformed(transform)
            .and_then(|bounds| {
                let margin = Vec3::splat(margin);
                Aabb3d::new(bounds.min() - margin, bounds.max() + margin)
            })
            .is_none_or(|bounds| self.clip.intersects_aabb(bounds))
    }
}

#[cfg(test)]
pub(crate) fn test_frame(
    world: &World,
    cameras: impl IntoIterator<Item = (Entity, nara_core::ViewMapping3d)>,
) -> RenderFramePacket {
    use nara_core::Color;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderTarget, RenderViewId, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    };

    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    for (order, (camera_entity, mapping)) in cameras.into_iter().enumerate() {
        views.push(ExtractedView {
            view_layers: world
                .get::<nara_render_data::Camera>(camera_entity)
                .map(|c| c.render_layers)
                .or_else(|| {
                    world
                        .get::<nara_render_data::RenderLayers>(camera_entity)
                        .copied()
                })
                .unwrap_or_default()
                .mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            viewport,
            mapping: mapping.into(),
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}
