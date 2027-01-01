use super::*;
use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{
    Allow, Commands, DetectChangesMut, Disabled, IntoScheduleConfigs, Or, Query, ResMut, SystemSet,
    With,
    bevy_ecs::{error::BevyError, schedule::ApplyDeferred},
};
use nara_render_frame::view_values::{CameraCanvasInputs, CameraCanvasSet};
use nara_scene::spatial::{SpatialExtractSet, SpatialFixedSet, SpatialSet, SpatialTaskSet};
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CameraHydrationSet;
#[derive(Resource, Default)]
struct Installed;
#[derive(Resource, Default)]
pub struct CameraDiagnostics(pub EntityHashMap<CameraError>);
#[derive(Component, Clone, Copy)]
#[component(clone_behavior=Ignore)]
pub struct CameraBinding {
    source: CameraSource,
    layer_input: Option<RenderLayers>,
    last_applied: Camera,
    created_camera: bool,
    incarnation: u64,
    adopted: Adoption,
    manual_disabled: bool,
}

#[derive(Clone, Copy, Default)]
struct Adoption {
    viewport: bool,
    pixels: bool,
    zoom: bool,
    layers: bool,
}

impl CameraBinding {
    pub fn accepted_enabled(&self) -> bool {
        self.source.enabled
    }
}

// In-place edits keep the binding. An explicit insert transfers ownership even if all
// values compare equal. A remove additionally retires the view identity.
pub(super) fn release(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(mut binding) = world.get_mut::<CameraBinding>(context.entity) {
        binding.created_camera = false;
    }
}

#[derive(Resource, Default)]
struct PreparationInstalled;

/// Install once even when both backends participate. Code-only cameras need no source sync.
pub fn install_camera_preparation(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<PreparationInstalled>() {
        return Ok(());
    }
    crate::install_atmosphere(app)?;
    app.init_resource::<CameraCanvasInputs>()?
        .init_resource::<CameraShotOverrides>()?
        .init_resource::<CameraPresentationPoses>()?
        .configure_sets(
            CoreStage::Extract,
            (
                CameraCanvasSet::Collect,
                CameraCanvasSet::Resolve,
                SpatialExtractSet::Sky,
            )
                .chain(),
        )?
        .add_systems(
            CoreStage::Extract,
            (
                clear_shots.in_set(SpatialExtractSet::PrepareCamera),
                prepare
                    .in_set(CameraCanvasSet::Collect)
                    .after(SpatialSet::ExtractPropagate)
                    .after(SpatialExtractSet::PrepareCamera),
            ),
        )?
        .init_resource::<PreparationInstalled>()?;
    Ok(())
}

pub fn install_camera_sources(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<Installed>() {
        return Ok(());
    }
    install_camera_preparation(app)?;
    app.init_resource::<CameraDiagnostics>()?
        .configure_sets(
            CoreStage::TaskUpdate,
            CameraHydrationSet
                .in_set(SpatialTaskSet::Cameras)
                .after(nara_scene::SceneUpdateSet)
                .after(nara_asset::AssetLoadSet::Publish),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            (reconcile, ApplyDeferred)
                .chain()
                .in_set(CameraHydrationSet),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            reconcile
                .after(SpatialFixedSet::Propagate)
                .before(SpatialFixedSet::CameraControls),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            reconcile
                .after(SpatialSet::SpatialPropagateInitial)
                .before(SpatialSet::CameraRig),
        )?
        .add_systems(
            CoreStage::Extract,
            reconcile
                .before(CameraCanvasSet::Collect)
                .in_set(SpatialExtractSet::PrepareCamera),
        )?
        .init_resource::<Installed>()?;
    Ok(())
}
use crate::CameraPresentationPoses;
fn clear_shots(mut overrides: ResMut<CameraShotOverrides>) {
    overrides.clear();
}
#[allow(clippy::type_complexity)]
fn prepare(
    mut inputs: ResMut<CameraCanvasInputs>,
    pipelines: Option<nara_ecs::Res<CameraPipelines>>,
    mut cameras: Query<(
        Entity,
        &Camera,
        &mut CameraIdentity,
        Option<&nara_scene::spatial::InheritedVisibility>,
        nara_ecs::Has<Disabled>,
        Option<&CameraBinding>,
    )>,
) -> Result<(), BevyError> {
    inputs.failed = true;
    inputs.declarations.clear();
    for (e, camera, mut identity, visibility, disabled, binding) in &mut cameras {
        if camera.is_active(binding, visibility, disabled) {
            if let Some(installed) = pipelines.as_deref() {
                installed.require(camera.kind()).map_err(BevyError::error)?;
            }
            camera.validate(e).map_err(BevyError::error)?;
            if let Some(preset) = camera.flat().and_then(|v| v.pixel_art) {
                inputs.declarations.push((e, camera.target, preset));
            }
        }
        let tag = camera.kind() as u8;
        if identity.pipeline_tag() != Some(tag) {
            identity.observe_pipeline(tag);
        }
    }
    inputs.failed = false;
    Ok(())
}
#[allow(clippy::type_complexity)]
fn reconcile(
    mut commands: Commands,
    mut errors: ResMut<CameraDiagnostics>,
    mut rows: Query<
        (
            Entity,
            Option<&CameraSource>,
            Option<&RenderLayers>,
            Option<&mut Camera>,
            Option<&CameraIdentity>,
            Option<&CameraBinding>,
        ),
        (
            Allow<Disabled>,
            Or<(With<CameraSource>, With<CameraBinding>)>,
        ),
    >,
) {
    if !errors.0.is_empty() {
        errors.0.retain(|e, _| rows.contains(*e));
    }
    for (e, source, layers, live, id, binding) in &mut rows {
        let incarnation = id.map_or(0, CameraIdentity::incarnation);
        let prior = binding.filter(|b| b.incarnation == incarnation);
        let Some(source) = source.copied() else {
            if prior.is_some_and(|b| b.created_camera) {
                commands.entity(e).remove::<Camera>();
            }
            commands.entity(e).remove::<CameraBinding>();
            errors.0.remove(&e);
            continue;
        };
        let layer_input = layers.copied().filter(|_| source.render_layers.is_none());
        if live.is_some()
            && prior.is_some_and(|b| b.source == source && b.layer_input == layer_input)
        {
            if errors.0.contains_key(&e) {
                errors.0.remove(&e);
            }
            continue;
        }
        let Ok(mut desired) = Camera::from_source(&source, layer_input) else {
            errors.0.insert(
                e,
                CameraError::Invalid {
                    entity: e,
                    field: "source",
                },
            );
            continue;
        };
        let created_camera = live.is_none() || prior.is_some_and(|b| b.created_camera);
        let mut state = CameraBinding {
            source,
            layer_input,
            created_camera,
            incarnation,
            last_applied: prior.map_or_else(
                || live.as_deref().copied().unwrap_or(desired),
                |b| b.last_applied,
            ),
            adopted: prior.map_or(Adoption::default(), |b| b.adopted),
            manual_disabled: prior.is_some_and(|b| b.manual_disabled),
        };
        if let Some(mut current) = live {
            let mut updated = *current;
            state.manual_disabled |= !updated.enabled && state.last_applied.enabled;
            state.preserve_unbound(&mut desired);
            if (prior.is_none() && updated.kind() != source.pipeline)
                || !merge(&mut updated, &mut state.last_applied, &desired)
            {
                errors.0.insert(e, CameraError::Conflict(e));
                continue;
            }
            current.set_if_neq(updated);
        } else {
            if desired.validate(e).is_err() {
                errors.0.insert(
                    e,
                    CameraError::Invalid {
                        entity: e,
                        field: "projection",
                    },
                );
                continue;
            }
            commands.entity(e).insert(desired);
        }
        errors.0.remove(&e);
        commands.entity(e).insert(state);
    }
}

impl CameraBinding {
    fn preserve_unbound(&mut self, next: &mut Camera) {
        let last = &self.last_applied;
        if !self.created_camera || self.manual_disabled {
            next.enabled = last.enabled;
        }
        if self.created_camera {
            return;
        }
        let adopted = &mut self.adopted;
        adopted.viewport |= next.viewport.is_some() || next.normalized_viewport.is_some();
        adopted.layers |= self.source.render_layers.is_some() || self.layer_input.is_some();
        adopted.pixels |= self.source.pixel_art.is_some();
        adopted.zoom |= self.source.zoom != 1.;
        if !adopted.viewport {
            next.viewport = last.viewport;
            next.normalized_viewport = last.normalized_viewport;
        }
        if !adopted.layers {
            next.render_layers = last.render_layers;
        }
        if let (Some(d), Some(l)) = (next.flat_mut(), last.flat()) {
            if !adopted.pixels {
                d.pixel_art = l.pixel_art;
            }
            if !adopted.zoom
                && let (
                    CameraProjection::Orthographic { zoom, .. },
                    CameraProjection::Orthographic { zoom: old, .. },
                ) = (&mut next.projection, last.projection)
            {
                *zoom = old;
            }
        }
    }
}

// Never advance the comparison value of a leaf that the application has changed.
fn leaf<T: Copy + PartialEq>(live: &mut T, last: &mut T, next: T) {
    if *live == *last {
        *live = next;
        *last = next;
    }
}
macro_rules! fields {
    ($v:ident, $a:ident, $b:ident, $($key:ident),+) => {
        $(leaf(&mut $v.$key, &mut $a.$key, $b.$key);)+
    };
}
fn merge(live: &mut Camera, last: &mut Camera, next: &Camera) -> bool {
    fields!(
        live,
        last,
        next,
        enabled,
        order,
        clear_color,
        viewport_clear,
        render_layers
    );
    if let (Some(v), Some(a), Some(b)) = (&mut live.viewport, &mut last.viewport, next.viewport) {
        fields!(
            v,
            a,
            b,
            physical_x,
            physical_y,
            physical_width,
            physical_height
        );
    } else if let (Some(v), Some(a), Some(b)) = (
        live.normalized_viewport,
        last.normalized_viewport,
        next.normalized_viewport,
    ) {
        let edges = |v: NormalizedViewport| [v.x(), v.y(), v.right(), v.bottom()];
        let mut current = edges(v);
        let mut applied = edges(a);
        for (i, edge) in edges(b).into_iter().enumerate() {
            leaf(&mut current[i], &mut applied[i], edge);
        }
        let rect = |[l, t, r, b]: [f32; 4]| NormalizedViewport::from_edges(l, t, r, b);
        let (Some(v), Some(a)) = (rect(current), rect(applied)) else {
            return false;
        };
        live.normalized_viewport = Some(v);
        last.normalized_viewport = Some(a);
    } else if (live.viewport, live.normalized_viewport) == (last.viewport, last.normalized_viewport)
    {
        fields!(live, last, next, viewport, normalized_viewport);
    }
    if last.kind() != next.kind()
        || std::mem::discriminant(&last.projection) != std::mem::discriminant(&next.projection)
    {
        let mut original = *live;
        let cut = live.pbr().and_then(|p| p.history_cut);
        if let Some(p) = original.pbr_mut() {
            p.history_cut = None;
        }
        if let Some(p) = last.pbr_mut() {
            p.history_cut = None;
        }
        if original.pipeline != last.pipeline || live.projection != last.projection {
            return false;
        }
        last.projection = next.projection;
        live.projection = next.projection;
        last.pipeline = next.pipeline;
        live.pipeline = next.pipeline;
        if let Some(p) = live.pbr_mut() {
            p.history_cut = cut;
        }
    } else {
        use CameraPipeline::*;
        match (&mut live.pipeline, &mut last.pipeline, next.pipeline) {
            (Flat2d(v), Flat2d(a), Flat2d(b)) => {
                fields!(v, a, b, parallax);
                if let (Some(v), Some(a), Some(b)) =
                    (&mut v.pixel_art, &mut a.pixel_art, b.pixel_art)
                {
                    fields!(v, a, b, integer_scaling, pixel_snap, nearest_sampling);
                    leaf(
                        &mut v.virtual_resolution.x,
                        &mut a.virtual_resolution.x,
                        b.virtual_resolution.x,
                    );
                    leaf(
                        &mut v.virtual_resolution.y,
                        &mut a.virtual_resolution.y,
                        b.virtual_resolution.y,
                    );
                } else {
                    fields!(v, a, b, pixel_art);
                }
            }
            (Pbr3d(v), Pbr3d(a), Pbr3d(b)) => {
                fields!(v, a, b, aspect_ratio, msaa, shading, exposure);
            }
            _ => return false,
        }
        use CameraProjection::*;
        match (&mut live.projection, &mut last.projection, next.projection) {
            (
                Orthographic {
                    height,
                    zoom,
                    near,
                    far,
                },
                Orthographic {
                    height: h,
                    zoom: z,
                    near: n,
                    far: f,
                },
                Orthographic {
                    height: nh,
                    zoom: nz,
                    near: nn,
                    far: nf,
                },
            ) => {
                leaf(height, h, nh);
                leaf(zoom, z, nz);
                leaf(near, n, nn);
                leaf(far, f, nf);
            }
            (
                Perspective { fov_y, near, far },
                Perspective {
                    fov_y: y,
                    near: n,
                    far: f,
                },
                Perspective {
                    fov_y: ny,
                    near: nn,
                    far: nf,
                },
            ) => {
                leaf(fov_y, y, ny);
                leaf(near, n, nn);
                leaf(far, f, nf);
            }
            _ => return false,
        }
    }
    live.validate(Entity::PLACEHOLDER).is_ok()
}
