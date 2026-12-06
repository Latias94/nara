use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

use nara_asset::{AssetSlotRevision, Assets, Handle, model::MeshAsset};
use nara_core::Vec3;
use nara_ecs::{
    Entity, World,
    bevy_ecs::{
        change_detection::{DetectChanges, Tick},
        world::EntityRef,
    },
};
use nara_render_core::{RenderFramePacket, RenderTarget, RenderViewId};
use nara_render_data::RenderLayers;
use nara_scene::spatial::GlobalTransform3d;
use nara_window::{PrimaryWindowId, WindowId};

use crate::{
    LodGroup3d, LodGroup3dHandles, LodSettings3d, LodState, NotShadowCaster, ShadowLodPolicy,
    StandardMaterial,
    lod::{Band, LodDraw, Selection, capture_bands, select, transition},
};

use super::scene::Camera;

#[derive(Default)]
pub(super) struct LodViews {
    active: Vec<LodView>,
    targets: HashSet<RenderTarget>,
    complete: bool,
}

struct LodView {
    id: RenderViewId,
    target: RenderTarget,
    camera: Option<Entity>,
    order: (bool, i32),
    eye: Vec3,
    layers: RenderLayers,
}

impl LodViews {
    pub(super) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket], complete: bool) {
        let primary = world
            .get_resource::<PrimaryWindowId>()
            .map_or(WindowId::PRIMARY, |id| id.0);
        self.clear();
        self.complete = complete;
        self.targets
            .extend(frames.iter().map(|frame| frame.target().logical_id()));
        self.active.extend(
            frames
                .iter()
                .flat_map(|frame| {
                    let target = frame.target().logical_id();
                    frame.views().iter().map(move |view| (target, view))
                })
                .filter_map(|(target, view)| {
                    let camera = Camera::new(view.mapping_3d()?)?;
                    let eye = camera.mapping.camera_world_position().unwrap_or_else(|| {
                        if camera.eye.w != 0.0 {
                            camera.eye.truncate()
                        } else {
                            world
                                .get::<GlobalTransform3d>(view.camera_entity)
                                .map(GlobalTransform3d::translation)
                                .filter(|position| position.is_finite())
                                .unwrap_or(camera.near_center)
                        }
                    });
                    eye.is_finite().then_some(LodView {
                        id: view.id,
                        target,
                        camera: world
                            .entities()
                            .contains(view.camera_entity)
                            .then_some(view.camera_entity),
                        order: (
                            view.target.window_id(Some(primary)) != Some(primary),
                            view.order,
                        ),
                        eye,
                        layers: world
                            .get::<RenderLayers>(view.camera_entity)
                            .copied()
                            .unwrap_or_default(),
                    })
                }),
        );
        self.active.sort_by_key(|view| view.order);
    }

    pub(super) fn clear(&mut self) {
        self.active.clear();
        self.targets.clear();
        self.complete = false;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
}

/// Unfaded variants are shared by every view and the two kinds of shadow passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Variant {
    Authored,
    Level(usize),
    Dithered(RenderViewId, usize),
}

#[derive(Clone, Copy)]
pub(super) struct DrawRequest {
    pub(super) variant: Variant,
    pub(super) fade: f32,
    pub(super) shadow: bool,
}

impl DrawRequest {
    pub(super) const AUTHORED: Self = Self {
        variant: Variant::Authored,
        fade: 0.0,
        shadow: true,
    };
}

#[derive(Clone, Copy)]
struct ViewSelection {
    config: (Tick, Option<Tick>, u32),
    camera: Option<Entity>,
    applied: Selection,
    filtered_distance: Option<f32>,
    last_resident: Option<usize>,
    drawn: [Option<Variant>; 2],
    seen: u64,
}

struct MeshSnapshot {
    revision: AssetSlotRevision,
    mesh: Arc<MeshAsset>,
    seen: u64,
}

#[derive(Default)]
pub(super) struct LodFrame {
    selections: HashMap<(RenderTarget, RenderViewId, Entity), ViewSelection>,
    mesh_snapshots: HashMap<Handle<MeshAsset>, MeshSnapshot>,
    extraction: u64,
    bands: Vec<Band>,
    assets: Vec<Option<LodDraw>>,
    requests: Vec<DrawRequest>,
}

impl LodFrame {
    pub(super) fn begin(&mut self) {
        self.extraction = self.extraction.wrapping_add(1);
    }

    pub(super) fn prune(&mut self, world: &World, views: &LodViews) {
        self.selections
            .retain(|&(target, view, entity), selection| {
                world.get::<LodGroup3d>(entity).is_some()
                    && selection
                        .camera
                        .is_none_or(|camera| world.entities().contains(camera))
                    && (views
                        .active
                        .iter()
                        .any(|current| current.id == view && current.target == target)
                        || (!views.complete && !views.targets.contains(&target)))
            });
    }

    pub(super) fn take_history(&mut self) -> Self {
        Self {
            selections: std::mem::take(&mut self.selections),
            extraction: self.extraction,
            ..Self::default()
        }
    }

    pub(super) fn clear_history(&mut self) {
        self.selections.clear();
    }

    pub(super) fn retire_target(&mut self, target: RenderTarget) {
        self.selections
            .retain(|&(previous, _, _), _| previous != target);
    }

    pub(super) fn finish(&mut self, views: &LodViews) {
        self.selections.retain(|&(target, _, _), state| {
            state.seen == self.extraction || (!views.complete && !views.targets.contains(&target))
        });
        self.mesh_snapshots
            .retain(|_, snapshot| snapshot.seen == self.extraction);
        self.assets.clear();
        self.requests.clear();
    }

    pub(super) fn shows(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        entity: Entity,
        variant: Variant,
    ) -> bool {
        self.selections
            .get(&(target, view, entity))
            .is_some_and(|state| state.drawn.contains(&Some(variant)))
    }

    pub(super) fn draw(&self, variant: Variant) -> Option<&LodDraw> {
        let index = match variant {
            Variant::Authored => return None,
            Variant::Level(index) | Variant::Dithered(_, index) => index,
        };
        self.assets.get(index)?.as_ref()
    }

    pub(super) fn prepare_group(
        &mut self,
        world: &World,
        views: &LodViews,
        entity: EntityRef<'_>,
        group: nara_ecs::Ref<'_, LodGroup3d>,
        transform: &GlobalTransform3d,
        layers: RenderLayers,
    ) {
        let handles = entity.get_ref::<LodGroup3dHandles>();
        capture_bands(&mut self.bands, &group, handles.as_deref());
        self.assets.clear();
        self.requests.clear();
        if let Some(handles) = &handles {
            for level in &handles.0 {
                let draw = (|| {
                    let material = match level.material {
                        Some(handle) => Some(
                            world
                                .get_resource::<Assets<StandardMaterial>>()?
                                .get(handle)?
                                .clone(),
                        ),
                        None => None,
                    };
                    let assets = world.get_resource::<Assets<MeshAsset>>()?;
                    let asset = assets.get(level.mesh)?;
                    let revision = assets.slot_revision(level.mesh);
                    let snapshot = match self.mesh_snapshots.entry(level.mesh) {
                        Entry::Occupied(entry) if entry.get().revision == revision => {
                            entry.into_mut()
                        }
                        entry => entry
                            .insert_entry(MeshSnapshot {
                                revision,
                                mesh: Arc::new(asset.clone()),
                                seen: self.extraction,
                            })
                            .into_mut(),
                    };
                    snapshot.seen = self.extraction;
                    Some(LodDraw {
                        mesh: Arc::clone(&snapshot.mesh),
                        material,
                    })
                })();
                self.assets.push(draw);
            }
        } else if let Some(state) = entity.get::<LodState>() {
            self.assets.extend(
                group
                    .levels
                    .iter()
                    .enumerate()
                    .map(|(index, &level)| state.draw(index, level).cloned()),
            );
        }

        let settings = entity.get::<LodSettings3d>().copied().unwrap_or_default();
        let transition_width = if settings.transition_width.is_finite() {
            settings.transition_width.max(0.0)
        } else {
            0.0
        };
        let config = (
            group.last_changed(),
            handles.as_ref().map(DetectChanges::last_changed),
            transition_width.to_bits(),
        );
        let margin = if group.hysteresis.is_finite() {
            group.hysteresis.max(0.0)
        } else {
            0.0
        };
        let mut primary_selection = Selection::Authored;
        for (i, view) in views.active.iter().enumerate() {
            let visible = layers.intersects(view.layers);
            if !visible && (i != 0 || settings.shadow_lod != ShadowLodPolicy::PrimaryView) {
                continue;
            }
            let key = (view.target, view.id, entity.id());
            let previous = self
                .selections
                .get(&key)
                .filter(|state| state.config == config);
            let distance = view.eye.distance(transform.translation());
            // The deadband holds a continuous distance for dithering across reversals.
            let dither = transition_width > 0.0 && distance.is_finite();
            let filtered_distance = dither.then(|| {
                previous
                    .and_then(|state| state.filtered_distance)
                    .map_or(distance, |filtered| {
                        filtered.clamp((distance - margin).max(0.0), distance + margin)
                    })
            });
            let desired = if let Some(distance) = filtered_distance {
                select(&self.bands, distance, None, 0.0)
            } else {
                select(
                    &self.bands,
                    distance,
                    previous.map(|state| state.applied),
                    margin,
                )
            };
            let resident = |index| self.assets.get(index).is_some_and(Option::is_some);
            let previous_resident = previous
                .and_then(|state| state.last_resident)
                .filter(|&index| resident(index));
            let selected = match desired {
                Selection::Level(index) if !resident(index) => {
                    previous_resident.map_or(Selection::Authored, Selection::Level)
                }
                selected => selected,
            };
            if i == 0 {
                primary_selection = selected;
            }
            let mut drawn = [None; 2];
            if visible {
                if let Some((outgoing, incoming, fraction)) = filtered_distance
                    .and_then(|distance| transition(&self.bands, distance, transition_width))
                    .filter(|(outgoing, incoming, _)| {
                        resident(*outgoing) && incoming.is_none_or(resident)
                    })
                {
                    let outgoing = Variant::Dithered(view.id, outgoing);
                    add_request(&mut self.requests, outgoing, fraction, false);
                    drawn[0] = Some(outgoing);
                    if let Some(incoming) = incoming {
                        let incoming = Variant::Dithered(view.id, incoming);
                        add_request(&mut self.requests, incoming, -fraction, false);
                        drawn[1] = Some(incoming);
                    }
                } else if let Some(variant) = variant(selected) {
                    add_request(&mut self.requests, variant, 0.0, false);
                    drawn[0] = Some(variant);
                }
            }
            let last_resident = match selected {
                Selection::Level(index) => Some(index),
                _ => previous_resident,
            };
            self.selections.insert(
                key,
                ViewSelection {
                    config,
                    camera: view.camera,
                    applied: selected,
                    filtered_distance,
                    last_resident,
                    drawn,
                    seen: self.extraction,
                },
            );
        }
        if !layers.is_empty() && !entity.contains::<NotShadowCaster>() {
            let policy = match settings.shadow_lod {
                ShadowLodPolicy::HighestDetail => self.bands.first().map(|band| band.index),
                ShadowLodPolicy::Coarsest => self.bands.last().map(|band| band.index),
                ShadowLodPolicy::FixedLevel { index } => Some(usize::from(index)),
                ShadowLodPolicy::PrimaryView => None,
            };
            let shadow = if settings.shadow_lod == ShadowLodPolicy::PrimaryView {
                primary_selection
            } else {
                policy
                    .filter(|&index| self.assets.get(index).is_some_and(Option::is_some))
                    .map_or(Selection::Authored, Selection::Level)
            };
            if let Some(variant) = variant(shadow) {
                add_request(&mut self.requests, variant, 0.0, true);
            }
        }
    }

    pub(super) fn requests(&self) -> &[DrawRequest] {
        &self.requests
    }
}

fn variant(selection: Selection) -> Option<Variant> {
    match selection {
        Selection::Authored => Some(Variant::Authored),
        Selection::Culled => None,
        Selection::Level(index) => Some(Variant::Level(index)),
    }
}

fn add_request(requests: &mut Vec<DrawRequest>, variant: Variant, fade: f32, shadow: bool) {
    if let Some(request) = requests
        .iter_mut()
        .find(|request| request.variant == variant)
    {
        request.shadow |= shadow;
    } else {
        requests.push(DrawRequest {
            variant,
            fade,
            shadow,
        });
    }
}

#[cfg(test)]
mod tests {
    use nara_asset::{allocate_anonymous_handle, model::MeshAttributes};
    use nara_core::{Color, Mat4};
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, ViewMapping3d, ViewportRect,
    };
    use nara_scene::spatial::Transform3d;
    use nara_window::{Window, WindowResolution};

    use crate::{LodLevel3dHandles, Projection3d};

    use super::*;

    const VIEWPORT: ViewportRect = match ViewportRect::new(0, 0, 8, 8) {
        Some(viewport) => viewport,
        None => panic!("invalid test viewport"),
    };
    const PROJECTION: Projection3d = Projection3d::Orthographic {
        viewport_height: 4.0,
        near: 2.0,
        far: 40.0,
    };

    fn mesh(world: &mut World) -> Handle<MeshAsset> {
        let handle = allocate_anonymous_handle().unwrap();
        install_mesh(world, handle);
        handle
    }

    fn install_mesh(world: &mut World, handle: Handle<MeshAsset>) {
        world.get_resource_or_init::<Assets<MeshAsset>>().insert(
            handle,
            MeshAsset::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![0, 1, 2],
                MeshAttributes::default(),
            )
            .unwrap(),
        );
    }

    fn group(world: &mut World, meshes: [Handle<MeshAsset>; 2]) -> Entity {
        world
            .spawn((
                LodGroup3d {
                    hysteresis: 1.0,
                    ..Default::default()
                },
                LodSettings3d {
                    shadow_lod: ShadowLodPolicy::PrimaryView,
                    ..Default::default()
                },
                LodGroup3dHandles(
                    [5.0, f32::INFINITY]
                        .into_iter()
                        .zip(meshes)
                        .map(|(max_distance, mesh)| LodLevel3dHandles {
                            mesh,
                            max_distance,
                            material: None,
                        })
                        .collect(),
                ),
            ))
            .id()
    }

    fn window(id: WindowId) -> Window {
        Window {
            id,
            resolution: WindowResolution::new(8, 8),
            ..Default::default()
        }
    }

    fn view(id: RenderViewId, camera: Entity, window: WindowId, distance: f32) -> ExtractedView {
        ExtractedView::from_camera(
            id,
            camera,
            RenderTarget::Window(window),
            VIEWPORT,
            PROJECTION
                .view_mapping(Mat4::from_translation(Vec3::Z * distance), VIEWPORT)
                .unwrap(),
            0,
            Some(Color::BLACK),
        )
    }

    fn packet(
        window: &Window,
        views: impl IntoIterator<Item = ExtractedView>,
    ) -> RenderFramePacket {
        let mut extracted = ExtractedViews::default();
        for view in views {
            extracted.push(view);
        }
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &extracted,
        );
        builder.primary_window(Some(WindowId::PRIMARY));
        builder.add_window(window, true);
        builder.build().unwrap().packets()[0].clone()
    }

    fn prepare(frame: &mut LodFrame, world: &World, group: Entity, views: &LodViews) {
        frame.prune(world, views);
        frame.begin();
        let entity = world.entity(group);
        frame.prepare_group(
            world,
            views,
            entity,
            entity.get_ref().unwrap(),
            &GlobalTransform3d::IDENTITY,
            RenderLayers::DEFAULT,
        );
    }

    #[test]
    fn single_target_submissions_preserve_other_windows_and_retire_absent_views() {
        let mut world = World::new();
        let mesh = mesh(&mut world);
        let entity = group(&mut world, [mesh; 2]);
        let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
        let [first, second] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
        let left = window(WindowId::PRIMARY);
        let right = window(WindowId::new(2));
        let mut views = LodViews::default();
        let mut lods = LodFrame::default();
        for (window, id, camera, eye, level) in [
            (&left, first, cameras[0], 4.0, 0),
            (&right, second, cameras[1], 7.0, 1),
            (&left, first, cameras[0], 5.5, 0),
        ] {
            let packet = packet(window, [view(id, camera, window.id, eye)]);
            views.capture(&world, &[&packet], false);
            prepare(&mut lods, &world, entity, &views);
            lods.finish(&views);
            assert!(lods.shows(
                packet.target().logical_id(),
                id,
                entity,
                Variant::Level(level)
            ));
        }
        let left_target = RenderTarget::Window(left.id);
        let right_target = RenderTarget::Window(right.id);
        assert!(lods.shows(right_target, second, entity, Variant::Level(1)));
        let removed = packet(&right, []);
        views.capture(&world, &[&removed], false);
        lods.prune(&world, &views);
        assert!(
            !lods
                .selections
                .contains_key(&(right_target, second, entity))
        );
        assert!(lods.selections.contains_key(&(left_target, first, entity)));
        world.despawn(entity);
        lods.prune(&world, &views);
        lods.begin();
        lods.finish(&views);
        assert!(lods.selections.is_empty());
        assert!(lods.mesh_snapshots.is_empty());
    }

    #[test]
    fn lod_hysteresis_follows_the_physical_destination_of_a_reused_view() {
        let mut world = World::new();
        let mesh = mesh(&mut world);
        let entity = group(&mut world, [mesh; 2]);
        let camera = world.spawn_empty().id();
        let id = RenderViewId::try_acquire().unwrap();
        let window = window(WindowId::PRIMARY);
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), VIEWPORT.extent())
                .unwrap();
        let first = packet(&window, [view(id, camera, window.id, 4.0)]);
        let later = packet(&window, [view(id, camera, window.id, 5.5)]);
        let offscreen = later.with_image_target(image).unwrap();
        let mut views = LodViews::default();
        let mut lods = LodFrame::default();
        for (packet, level) in [(&first, 0), (&offscreen, 1), (&later, 0)] {
            views.capture(&world, &[packet], false);
            prepare(&mut lods, &world, entity, &views);
            lods.finish(&views);
            assert!(lods.shows(
                packet.target().logical_id(),
                id,
                entity,
                Variant::Level(level)
            ));
        }
    }

    #[test]
    fn instance_history_keeps_lod_selection_without_retaining_mesh_assets() {
        let mut world = World::new();
        let handle = mesh(&mut world);
        let entity = group(&mut world, [handle; 2]);
        let camera = world.spawn_empty().id();
        let id = RenderViewId::try_acquire().unwrap();
        let window = window(WindowId::PRIMARY);
        let packet = packet(&window, [view(id, camera, window.id, 4.0)]);
        let mut views = LodViews::default();
        views.capture(&world, &[&packet], false);
        let mut instances = crate::gpu::instances::InstanceTable::default();
        prepare(&mut instances.lods, &world, entity, &views);
        instances.lods.finish(&views);
        let mesh = Arc::downgrade(&instances.lods.mesh_snapshots[&handle].mesh);
        world.resource_mut::<Assets<MeshAsset>>().remove(handle);

        let history = instances.take_history();
        drop(instances);
        assert!(mesh.upgrade().is_none());
        assert!(
            history
                .lods
                .shows(packet.target().logical_id(), id, entity, Variant::Level(0))
        );
    }

    #[test]
    fn primary_shadow_policy_preserves_the_packet_order_of_tied_cameras() {
        let mut world = World::new();
        let mesh = mesh(&mut world);
        let entity = group(&mut world, [mesh; 2]);
        let mut cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
        cameras.sort_by_key(|entity| entity.to_bits());
        let mut ids = std::array::from_fn::<_, 2, _>(|_| RenderViewId::try_acquire().unwrap());
        ids.sort();
        let primary = window(WindowId::PRIMARY);
        let packet = packet(
            &primary,
            [
                view(ids[1], cameras[0], primary.id, 4.0),
                view(ids[0], cameras[1], primary.id, 8.0),
            ],
        );
        assert_eq!(packet.views()[0].id, ids[1]);
        let mut views = LodViews::default();
        views.capture(&world, &[&packet], true);
        let mut lods = LodFrame::default();
        prepare(&mut lods, &world, entity, &views);
        let casters: Vec<_> = lods
            .requests()
            .iter()
            .filter(|request| request.shadow)
            .map(|request| request.variant)
            .collect();
        assert_eq!(casters, [Variant::Level(0)]);
    }

    #[test]
    fn combined_orthographic_matrix_uses_the_camera_pose_not_the_near_plane() {
        let mut world = World::new();
        let mesh = mesh(&mut world);
        let entity = group(&mut world, [mesh; 2]);
        let eye = Vec3::Z * 6.0;
        let camera = world
            .spawn(GlobalTransform3d::from_transform(
                Transform3d::from_translation(eye),
            ))
            .id();
        let primary = window(WindowId::PRIMARY);
        let mut view = view(
            RenderViewId::try_acquire().unwrap(),
            camera,
            primary.id,
            6.0,
        );
        view.mapping = ViewMapping3d::new(view.mapping_3d().unwrap().world_to_clip_matrix())
            .unwrap()
            .into();
        let packet = packet(&primary, [view]);
        let mut views = LodViews::default();
        views.capture(&world, &[&packet], true);
        assert_eq!(views.active[0].eye, eye);
        let mut lods = LodFrame::default();
        prepare(&mut lods, &world, entity, &views);
        assert!(lods.shows(
            packet.target().logical_id(),
            view.id,
            entity,
            Variant::Level(1)
        ));
    }

    #[test]
    fn hysteresis_follows_the_resident_level_during_an_unready_transition() {
        let mut world = World::new();
        let near = mesh(&mut world);
        let far = allocate_anonymous_handle().unwrap();
        let entity = group(&mut world, [near, far]);
        let camera = world.spawn_empty().id();
        let id = RenderViewId::try_acquire().unwrap();
        let primary = window(WindowId::PRIMARY);
        let mut views = LodViews::default();
        let mut lods = LodFrame::default();
        for (distance, expected) in [(4.0, 0), (7.0, 0), (5.5, 0), (7.0, 1)] {
            if distance == 5.5 {
                install_mesh(&mut world, far);
            }
            let packet = packet(&primary, [view(id, camera, primary.id, distance)]);
            views.capture(&world, &[&packet], false);
            prepare(&mut lods, &world, entity, &views);
            lods.finish(&views);
            assert!(
                lods.shows(
                    packet.target().logical_id(),
                    id,
                    entity,
                    Variant::Level(expected)
                ),
                "distance {distance}"
            );
        }
    }
}
