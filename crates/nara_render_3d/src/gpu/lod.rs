use std::collections::{HashMap, HashSet};

use crate::gpu::ibl::CaptureRequest;
use nara_core::Vec3;
use nara_ecs::{
    Entity, World,
    bevy_ecs::{
        change_detection::{DetectChanges, Tick},
        world::EntityRef,
    },
};
use nara_render_core::{RenderFramePacket, RenderTarget, RenderViewId};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_render_data_3d::{NotShadowCaster, view_geometry::CameraGeometry3d as Camera};
use nara_scene::spatial::GlobalTransform;
use nara_window::{PrimaryWindowId, WindowId};

use crate::lod::{
    Band, LodDraw, LodGroup3d, LodSettings3d, LodSnapshots, LodState, Selection, ShadowLodPolicy,
    capture_bands, select, transition,
};

#[derive(Default)]
pub(super) struct LodViews {
    active: Vec<LodView>,
    pub(super) probes: Vec<(CaptureRequest, Vec3)>,
    targets: HashSet<RenderTarget>,
    complete: bool,
}

struct LodView {
    id: RenderViewId,
    target: RenderTarget,
    camera: Option<Entity>,
    order: (bool, i32, usize),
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
                .enumerate()
                .filter_map(|(packet_index, (target, view))| {
                    let camera = Camera::new(view.mapping_3d()?)?;
                    let eye = camera.mapping.camera_world_position().unwrap_or_else(|| {
                        if camera.eye.w != 0.0 {
                            camera.eye.truncate()
                        } else {
                            world
                                .get::<GlobalTransform>(view.camera_entity)
                                .map(|global| -> Vec3 {
                                    world
                                        .get_resource::<CameraPresentationPoses>()
                                        .map_or_else(
                                            || global.affine(),
                                            |poses| poses.resolve(view.camera_entity, global),
                                        )
                                        .translation
                                        .into()
                                })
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
                            packet_index,
                        ),
                        eye,
                        layers: RenderLayers::from_mask(view.view_layers),
                    })
                }),
        );
        self.active.sort_unstable_by_key(|view| view.order);
    }

    pub(super) fn clear(&mut self) {
        self.active.clear();
        self.probes.clear();
        self.targets.clear();
        self.complete = false;
    }

    pub(super) fn cameras(
        &self,
    ) -> impl Iterator<Item = (RenderTarget, RenderViewId, Entity)> + '_ {
        self.active
            .iter()
            .map(|v| (v.target, v.id, v.camera.unwrap_or(Entity::PLACEHOLDER)))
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
    config: (Tick, u32),
    camera: Option<Entity>,
    applied: Selection,
    filtered_distance: Option<f32>,
    last_resident: Option<usize>,
    drawn: [Option<Variant>; 2],
}

type ViewSelections = HashMap<(RenderViewId, Entity), ViewSelection>;

#[derive(Default)]
pub(super) struct LodFrame {
    selections: HashMap<RenderTarget, ViewSelections>,
    pending: HashMap<RenderTarget, ViewSelections>,
    retired: Vec<RenderTarget>,
    probe_selections: HashMap<(Entity, Entity), Variant>,
    snapshots: LodSnapshots,
    bands: Vec<Band>,
    assets: Vec<Option<LodDraw>>,
    resident: Option<std::sync::Arc<[Option<LodDraw>]>>,
    requests: Vec<DrawRequest>,
}

impl LodFrame {
    pub(super) fn begin(&mut self) {
        self.pending.clear();
        self.probe_selections.clear();
    }

    pub(super) fn prune(&mut self, world: &World, views: &LodViews) {
        self.retired.clear();
        self.selections.retain(|_, selections| {
            selections.retain(|&(_, entity), selection| {
                world.get::<LodGroup3d>(entity).is_some()
                    && selection
                        .camera
                        .is_none_or(|camera| world.entities().contains(camera))
            });
            !selections.is_empty()
        });
        if views.complete {
            self.retired.extend(
                self.selections
                    .keys()
                    .copied()
                    .filter(|target| !views.targets.contains(target)),
            );
        }
    }

    pub(super) fn take_history(&mut self) -> Self {
        Self {
            selections: std::mem::take(&mut self.selections),
            ..Self::default()
        }
    }

    pub(super) fn retire_targets(&mut self, retired: impl Fn(RenderTarget) -> bool) {
        self.selections.retain(|&target, _| !retired(target));
        self.pending.retain(|&target, _| !retired(target));
    }

    pub(super) fn finish_extraction(&mut self, submitted: bool) {
        if submitted {
            for target in &self.retired {
                self.selections.remove(target);
            }
        } else {
            self.pending.clear();
        }
        self.retired.clear();
    }

    pub(super) fn finish_target(&mut self, target: RenderTarget, submitted: bool) {
        let pending = self.pending.remove(&target);
        if submitted {
            if let Some(selections) = pending {
                self.selections.insert(target, selections);
            } else {
                self.selections.remove(&target);
            }
        }
    }

    pub(super) fn finish_prepare(&mut self) {
        self.snapshots.prune();
        self.resident = None;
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
        self.pending
            .get(&target)
            .and_then(|selections| selections.get(&(view, entity)))
            .is_some_and(|state| state.drawn.contains(&Some(variant)))
    }

    pub(super) fn shows_probe(&self, probe: Entity, entity: Entity, variant: Variant) -> bool {
        self.probe_selections.get(&(probe, entity)) == Some(&variant)
    }

    pub(super) fn draw(&self, variant: Variant) -> Option<&LodDraw> {
        let index = match variant {
            Variant::Authored => return None,
            Variant::Level(index) | Variant::Dithered(_, index) => index,
        };
        self.resident
            .as_deref()
            .unwrap_or(&self.assets)
            .get(index)?
            .as_ref()
    }

    pub(super) fn prepare_group(
        &mut self,
        world: &World,
        views: &LodViews,
        entity: EntityRef<'_>,
        group: nara_ecs::Ref<'_, LodGroup3d>,
        transform: &GlobalTransform,
        layers: RenderLayers,
    ) {
        self.assets.clear();
        self.requests.clear();
        let state = entity
            .get::<LodState>()
            .filter(|state| state.group_tick == Some(group.last_changed()));
        self.resident = state.map(|state| state.levels.clone());
        let bands = if let Some(state) = state {
            &state.bands
        } else {
            // Standalone extraction can run without the hydration schedule.
            capture_bands(&mut self.bands, &group);
            self.assets.extend(group.levels.iter().map(|level| {
                self.snapshots
                    .resolve(world, &level.mesh, level.material.as_ref())
            }));
            &self.bands
        };
        let assets = self.resident.as_deref().unwrap_or(&self.assets);
        let resident = |index| assets.get(index).is_some_and(Option::is_some);
        let settings = entity.get::<LodSettings3d>().copied().unwrap_or_default();
        let transform = world.get_resource::<CameraPresentationPoses>().map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity.id(), transform),
        );
        let transition_width = if settings.transition_width.is_finite() {
            settings.transition_width.max(0.0)
        } else {
            0.0
        };
        let config = (group.last_changed(), transition_width.to_bits());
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
            let key = (view.id, entity.id());
            let previous = self
                .selections
                .get(&view.target)
                .and_then(|selections| selections.get(&key))
                .filter(|state| state.config == config && state.camera == view.camera);
            let distance = view.eye.distance(transform.translation.into());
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
                select(bands, distance, None, 0.0)
            } else {
                select(bands, distance, previous.map(|state| state.applied), margin)
            };

            let previous_resident = previous
                .and_then(|state| state.last_resident)
                .filter(|&index| resident(index));
            let selected = match desired {
                Selection::Level(index) if !resident(index) => {
                    nara_render_data_3d::lod_selection::nearest_resident(
                        bands,
                        index,
                        previous_resident,
                        resident,
                    )
                }
                selected => selected,
            };
            if i == 0 {
                primary_selection = selected;
            }
            let mut drawn = [None; 2];
            if visible {
                if let Some((outgoing, incoming, fraction)) = filtered_distance
                    .and_then(|distance| transition(bands, distance, transition_width))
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
            self.pending.entry(view.target).or_default().insert(
                key,
                ViewSelection {
                    config,
                    camera: view.camera,
                    applied: selected,
                    filtered_distance,
                    last_resident,
                    drawn,
                },
            );
        }
        for &(probe, origin) in &views.probes {
            if probe.key().1 == entity.id() || !layers.intersects(probe.settings().capture_layers) {
                continue;
            }
            let distance = origin.distance(transform.translation.into());
            let selected = match select(bands, distance, None, 0.0) {
                Selection::Level(index) if !resident(index) => {
                    nara_render_data_3d::lod_selection::nearest_resident(
                        bands, index, None, resident,
                    )
                }
                selected => selected,
            };
            if let Some(variant) = variant(selected) {
                self.probe_selections
                    .insert((probe.key().1, entity.id()), variant);
                add_request(&mut self.requests, variant, 0.0, false);
            }
        }
        if !layers.is_empty() && !entity.contains::<NotShadowCaster>() {
            let policy = match settings.shadow_lod {
                ShadowLodPolicy::HighestDetail => bands.first().map(|band| band.index),
                ShadowLodPolicy::Coarsest => bands.last().map(|band| band.index),
                ShadowLodPolicy::FixedLevel { index } => Some(usize::from(index)),
                ShadowLodPolicy::PrimaryView => None,
            };
            let shadow = if settings.shadow_lod == ShadowLodPolicy::PrimaryView {
                primary_selection
            } else if matches!(
                settings.shadow_lod,
                ShadowLodPolicy::HighestDetail | ShadowLodPolicy::Coarsest
            ) && let Some(index) = policy
            {
                nara_render_data_3d::lod_selection::nearest_resident(bands, index, None, resident)
            } else {
                policy
                    .filter(|&index| resident(index))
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
#[path = "../../tests/unit/extract/gpu/lod/inline_tests.rs"]
mod tests;
