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

use super::{reflections::CaptureRequest, scene::Camera};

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
        self.probes.clear();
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
    probe_selections: HashMap<(Entity, Entity), Variant>,
    mesh_snapshots: HashMap<Handle<MeshAsset>, MeshSnapshot>,
    extraction: u64,
    bands: Vec<Band>,
    assets: Vec<Option<LodDraw>>,
    requests: Vec<DrawRequest>,
}

impl LodFrame {
    pub(super) fn begin(&mut self) {
        self.extraction = self.extraction.wrapping_add(1);
        self.probe_selections.clear();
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

    pub(super) fn shows_probe(&self, probe: Entity, entity: Entity, variant: Variant) -> bool {
        self.probe_selections.get(&(probe, entity)) == Some(&variant)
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
        for &(probe, origin) in &views.probes {
            if probe.key.1 == entity.id() || !layers.intersects(probe.settings.capture_layers) {
                continue;
            }
            let distance = origin.distance(transform.translation());
            let selected = match select(&self.bands, distance, None, 0.0) {
                Selection::Level(index) if self.assets.get(index).is_none_or(Option::is_none) => {
                    Selection::Authored
                }
                selected => selected,
            };
            if let Some(variant) = variant(selected) {
                self.probe_selections
                    .insert((probe.key.1, entity.id()), variant);
                add_request(&mut self.requests, variant, 0.0, false);
            }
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
#[path = "../../tests/unit/gpu/lod/inline_tests.rs"]
mod tests;
