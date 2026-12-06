//! Orthographic camera tracking and presentation effects.

#[cfg(feature = "camera-scene")]
mod authored;
mod extract;
mod parallax;
#[cfg(feature = "camera-scene")]
pub use authored::CameraSourceHydrationSet;
#[cfg(feature = "sprites")]
pub(crate) use extract::CameraLayers2d;
pub use extract::{CAMERA_2D_PLUGIN_ID, Camera2dPlugin};
pub use nara_render_data::{CameraBounds2d, CameraRig2d, CameraShake2d, ParallaxLayer2d};

use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Query, Ref, Res, Resource,
    SystemParam, With, Without, bevy_ecs::change_detection::Tick,
};
use nara_scene::{
    SceneManager, SceneMember,
    spatial::{GlobalTransform2d, Transform2d},
};

use nara_render_core::{
    RenderTarget, RenderViewId, ViewMapping2d, ViewportRect,
    view::{CameraViewIdentity, orthographic_half_extents},
    viewport_clip_to_physical, viewport_physical_to_clip,
};

type CameraIdentity = CameraViewIdentity<Camera2d>;

/// An orthographic scene camera.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(CameraIdentity, Transform2d)]
#[component(on_remove = CameraIdentity::retire)]
pub struct Camera2d {
    pub target: RenderTarget,
    /// Authored raster rectangle, in canvas pixels with a fixed canvas or target pixels otherwise.
    /// `None` fills the raster. Extraction clips explicit rectangles to the available raster.
    pub viewport: Option<ViewportRect>,
    /// Overrides the target clear. Otherwise the first view clears and later views load.
    pub clear_color: Option<Color>,
    pub viewport_height: f32,
    pub order: i32,
    /// Whether to extract a view for this camera.
    pub enabled: bool,
    /// Positive, finite magnification. A value of `2.0` halves the world-space view height.
    pub zoom: f32,
}

impl Default for Camera2d {
    fn default() -> Self {
        Self {
            target: RenderTarget::PrimaryWindow,
            viewport: None,
            clear_color: None,
            viewport_height: 720.0,
            order: 0,
            enabled: true,
            zoom: 1.0,
        }
    }
}

impl Camera2d {
    #[must_use]
    pub const fn with_viewport_height(mut self, height: f32) -> Self {
        self.viewport_height = height;
        self
    }

    #[must_use]
    pub fn with_clear_color(mut self, color: impl Into<Option<Color>>) -> Self {
        self.clear_color = color.into();
        self
    }

    #[must_use]
    pub const fn with_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    #[must_use]
    pub const fn with_target(mut self, target: RenderTarget) -> Self {
        self.target = target;
        self
    }

    /// Unprojects target raster pixels with the supplied camera pose and resolved viewport.
    /// Coordinates outside the viewport are extrapolated. For a rigged view, use
    /// [`ExtractedView::viewport_to_world`](nara_render_core::ExtractedView::viewport_to_world).
    #[must_use]
    pub fn screen_to_world(
        &self,
        screen_pos: Vec2,
        transform: &GlobalTransform2d,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let clip = viewport_physical_to_clip(viewport, screen_pos)?;
        let world = self.mapping(transform, viewport)?.clip_to_world(clip);
        world.is_finite().then_some(world)
    }

    /// Projects a point to target raster pixels with the supplied pose and resolved viewport.
    #[must_use]
    pub fn world_to_screen(
        &self,
        world_pos: Vec2,
        transform: &GlobalTransform2d,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let screen = viewport_clip_to_physical(
            viewport,
            self.mapping(transform, viewport)?.world_to_clip(world_pos),
        );
        screen.is_finite().then_some(screen)
    }

    fn mapping(
        &self,
        transform: &GlobalTransform2d,
        viewport: ViewportRect,
    ) -> Option<ViewMapping2d> {
        ViewMapping2d::from_orthographic_half_extents(transform.matrix(), self.half_view(viewport)?)
    }

    fn half_view(&self, viewport: ViewportRect) -> Option<Vec2> {
        if !self.zoom.is_finite() || self.zoom <= 0.0 || self.viewport_height <= 0.0 {
            return None;
        }
        orthographic_half_extents(self.viewport_height / self.zoom, viewport)
    }
}

const ID: PluginId = PluginId::new("nara.camera-rig-2d");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ID, PluginCategory::Render).requires_plugins(&[CAMERA_2D_PLUGIN_ID]);

/// Enables rig tracking and shake during view extraction. With `camera-scene` it also hydrates
/// authored cameras in `TaskUpdate` after ready scene switches.
/// Later source edits update camera fields that still match their last applied values.
#[derive(Debug, Default, Clone, Copy)]
pub struct CameraRig2dPlugin;

impl Plugin for CameraRig2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<CameraRigsEnabled>()?;
        #[cfg(feature = "camera-scene")]
        authored::install(app)?;
        Ok(())
    }
}

/// A live follow target for a code-first camera. Overrides the authored scene reference.
#[derive(Debug, Clone, Copy, Component)]
pub struct CameraTarget2d(pub Entity);

/// Live trauma for a [`CameraShake2d`] rig.
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraShake2dState {
    initial: Option<f32>,
    trauma: f32,
}

impl CameraShake2dState {
    #[must_use]
    pub const fn trauma(&self) -> f32 {
        self.trauma
    }

    pub fn clear(&mut self, settings: &CameraShake2d) {
        self.initial = Some(valid_trauma(settings.initial_trauma));
        self.trauma = 0.0;
    }

    /// Adds a finite positive impulse, saturating at full trauma.
    pub fn add_trauma(&mut self, amount: f32) {
        if amount.is_finite() && amount > 0.0 {
            self.trauma = (valid_trauma(self.trauma) + amount).min(1.0);
        }
    }

    fn advance(&mut self, shake: &CameraShake2d, time: &VirtualTime) -> Affine2 {
        let initial = valid_trauma(shake.initial_trauma);
        if self.initial.replace(initial) != Some(initial) {
            self.add_trauma(initial);
        }
        let trauma = self.trauma;
        self.trauma = (trauma - nonnegative(shake.decay) * time.delta_seconds()).max(0.0);
        sample_shake(shake, trauma, time.elapsed_seconds())
    }
}

fn sample_shake(shake: &CameraShake2d, trauma: f32, elapsed: f64) -> Affine2 {
    if trauma == 0.0 {
        return Affine2::IDENTITY;
    }
    let strength = trauma * trauma;
    let translation = strength
        * Vec2::new(
            nonnegative(shake.max_translation.x) * shake_noise(shake.seed, elapsed * 9.0),
            nonnegative(shake.max_translation.y)
                * shake_noise(shake.seed ^ 0xa511_e9b3, elapsed * 11.0),
        );
    let rotation = strength
        * nonnegative(shake.max_rotation)
        * shake_noise(shake.seed ^ 0x63d8_3595, elapsed * 13.0);
    Affine2::from_angle_translation(rotation, translation)
}

fn shake_noise(seed: u32, time: f64) -> f32 {
    let time = time.rem_euclid(4_294_967_296.0);
    let lattice = time.floor() as u32;
    let t = time.fract();
    // Quintic interpolation gives matching first and second derivatives at the lattice points.
    let weight = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let value = |lattice: u32| {
        let mut bits = lattice ^ seed;
        bits = (bits ^ (bits >> 16)).wrapping_mul(0x7feb_352d);
        bits = (bits ^ (bits >> 15)).wrapping_mul(0x846c_a68b);
        f64::from(bits ^ (bits >> 16)) * (2.0 / f64::from(u32::MAX)) - 1.0
    };
    ((1.0 - weight) * value(lattice) + weight * value(lattice.wrapping_add(1))) as f32
}

fn nonnegative(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

fn valid_trauma(value: f32) -> f32 {
    nonnegative(value).min(1.0)
}

#[derive(Default, Resource)]
struct CameraRigsEnabled;

#[derive(Default, PartialEq, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraTracking2d(Option<Tracking>);

pub(super) fn register_rig_requirements(app: &mut App) -> Result<(), PluginError> {
    let world = app.world_mut()?;
    let _ = world.try_register_required_components::<CameraRig2d, CameraTracking2d>();
    let _ = world.try_register_required_components::<CameraShake2d, CameraShake2dState>();
    Ok(())
}

pub(super) fn ensure_rig_state(
    mut commands: Commands,
    rigs: Query<Entity, (With<CameraRig2d>, Without<CameraTracking2d>)>,
    shakes: Query<Entity, (With<CameraShake2d>, Without<CameraShake2dState>)>,
    old_rigs: Query<Entity, (Without<CameraRig2d>, With<CameraTracking2d>)>,
    old_shakes: Query<Entity, (Without<CameraShake2d>, With<CameraShake2dState>)>,
) {
    for entity in &rigs {
        commands
            .entity(entity)
            .try_insert(CameraTracking2d::default());
    }
    for entity in &shakes {
        commands
            .entity(entity)
            .try_insert(CameraShake2dState::default());
    }
    for entity in &old_rigs {
        commands.entity(entity).try_remove::<CameraTracking2d>();
    }
    for entity in &old_shakes {
        commands.entity(entity).try_remove::<CameraShake2dState>();
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Tracking {
    view: RenderViewId,
    rig_added: Tick,
    anchor: Vec2,
    center: Vec2,
    target: Option<TargetSample>,
}

#[derive(Clone, Copy, PartialEq)]
struct TargetSample {
    entity: Entity,
    position: Vec2,
    velocity: Vec2,
}

impl TargetSample {
    fn capture(entity: Entity, position: Vec2, previous: Option<Self>, delta: f32) -> Self {
        let velocity = previous
            .filter(|previous| previous.entity == entity)
            .map_or(Vec2::ZERO, |previous| {
                if delta > 0.0 {
                    (position - previous.position) / delta
                } else if position == previous.position {
                    previous.velocity
                } else {
                    Vec2::ZERO
                }
            });
        let velocity = if velocity.is_finite() {
            velocity
        } else {
            Vec2::ZERO
        };
        Self {
            entity,
            position,
            velocity,
        }
    }
}

#[derive(SystemParam)]
struct CameraRigExtraction<'w, 's> {
    enabled: Option<Res<'w, CameraRigsEnabled>>,
    rigs: Query<'w, 's, (Ref<'static, CameraRig2d>, &'static mut CameraTracking2d)>,
    shakes: Query<'w, 's, (&'static CameraShake2d, &'static mut CameraShake2dState)>,
    bounds: Query<'w, 's, &'static CameraBounds2d>,
    targets: Query<
        'w,
        's,
        (
            Option<&'static CameraTarget2d>,
            Option<&'static SceneMember>,
        ),
    >,
    scenes: Option<Res<'w, SceneManager>>,
    globals: Query<'w, 's, &'static GlobalTransform2d>,
    #[cfg(feature = "camera-scene")]
    authored: Query<'w, 's, &'static authored::HydratedCamera2d>,
}

impl CameraRigExtraction<'_, '_> {
    #[cfg(feature = "camera-scene")]
    fn is_active(&self, entity: Entity) -> bool {
        self.authored
            .get(entity)
            .map_or(true, authored::HydratedCamera2d::is_active)
    }

    #[cfg(not(feature = "camera-scene"))]
    const fn is_active(&self, _: Entity) -> bool {
        true
    }

    fn advance_shake(&mut self, entity: Entity, time: &VirtualTime) -> Affine2 {
        if self.enabled.is_none() {
            return Affine2::IDENTITY;
        }
        let Ok((shake, mut state)) = self.shakes.get_mut(entity) else {
            return Affine2::IDENTITY;
        };
        state.advance(shake, time)
    }

    fn pose(
        &mut self,
        entity: Entity,
        view: RenderViewId,
        base: Affine2,
        half_view: Vec2,
        shake: Affine2,
        delta: f32,
    ) -> Affine2 {
        if self.enabled.is_none() {
            return base;
        }
        let mut display = Affine2 {
            matrix2: shake.matrix2 * base.matrix2,
            translation: base.translation,
        };
        let Ok((rig, mut tracking)) = self.rigs.get_mut(entity) else {
            let center = base.translation + shake.translation;
            if center.is_finite() {
                display.translation = center;
            }
            return display;
        };

        let mut current = Tracking {
            view,
            rig_added: rig.added(),
            anchor: base.translation,
            center: base.translation,
            target: None,
        };
        if let Some(previous) = tracking.0
            && previous.view == view
            && previous.rig_added == current.rig_added
            && previous.anchor == current.anchor
        {
            current = previous;
        }
        let bounds = self
            .bounds
            .get(entity)
            .ok()
            .copied()
            .filter(|bounds| bounds.is_valid());
        let half_footprint = world_half_footprint(base, half_view);
        let limits = bounds.map(|bounds| bounds.center_limits(half_footprint));
        let center = constrain(current.center, limits, None);
        let target = self.targets.get(entity).ok().and_then(|(live, member)| {
            live.map(|target| target.0).or_else(|| {
                self.scenes
                    .as_deref()?
                    .entities(member?.0)?
                    .get(&rig.target?)
                    .copied()
            })
        });
        current.target = target
            .filter(|&target| target != entity)
            .and_then(|target| {
                let position = self.globals.get(target).ok()?.translation();
                position
                    .is_finite()
                    .then(|| TargetSample::capture(target, position, current.target, delta))
            });
        let goal = current.target.map_or(center, |target| {
            let seconds = Vec2::new(nonnegative(rig.look_ahead.x), nonnegative(rig.look_ahead.y));
            let predicted = target.position + target.velocity * seconds;
            let goal = if predicted.is_finite() {
                predicted
            } else {
                target.position
            };
            rig.tracking_goal(base, center, goal)
        });
        let goal = constrain(goal, limits, None);
        current.center = center;
        if goal != center {
            let smoothed = center.lerp(goal, rig.follow_weight(delta));
            if smoothed.is_finite() {
                current.center = constrain(smoothed, limits, None);
            }
        }
        tracking.set_if_neq(CameraTracking2d(Some(current)));

        let display_limits = bounds.map(|bounds| {
            let shaken = world_half_footprint(display, half_view);
            let half_world = bounds.max * 0.5 - bounds.min * 0.5;
            if (shaken.cmpgt(half_world) & half_footprint.cmple(half_world)).any() {
                // Keep a fitting view inside the world when rotation would make it too large.
                display.matrix2 = base.matrix2;
                bounds.center_limits(half_footprint)
            } else {
                bounds.center_limits(shaken)
            }
        });
        let offset = current.center + shake.translation;
        let center = if offset.is_finite() {
            offset
        } else {
            current.center
        };
        display.translation = constrain(center, display_limits, rig.pixel_snap);
        display
    }
}

fn world_half_footprint(base: Affine2, half_view: Vec2) -> Vec2 {
    base.matrix2.x_axis.abs() * half_view.x + base.matrix2.y_axis.abs() * half_view.y
}

fn constrain(center: Vec2, limits: Option<(Vec2, Vec2)>, pixel_snap: Option<f32>) -> Vec2 {
    let (min, max) = limits.unwrap_or((Vec2::splat(f32::MIN), Vec2::splat(f32::MAX)));
    let Some(ppu) = pixel_snap.filter(|&ppu| ppu.is_finite() && ppu > 0.0) else {
        return center.clamp(min, max);
    };
    let ppu = f64::from(ppu);
    let snap = |value: f32, min: f32, max: f32| {
        let first_pixel = (f64::from(min) * ppu).ceil();
        let last_pixel = (f64::from(max) * ppu).floor();
        if first_pixel > last_pixel {
            return value.clamp(min, max);
        }
        let pixel = (f64::from(value) * ppu)
            .round()
            .clamp(first_pixel, last_pixel);
        (pixel / ppu) as f32
    };
    Vec2::new(snap(center.x, min.x, max.x), snap(center.y, min.y, max.y)).clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::shake_noise;

    #[test]
    fn shake_noise_is_seeded_bounded_and_smooth_across_lattice_points() {
        for lattice in 1..32 {
            let time = f64::from(lattice);
            let center = shake_noise(42, time);
            assert!((-1.0..=1.0).contains(&center));
            assert_ne!(center, shake_noise(43, time));
            // Each lattice join is flat on both sides, even with a steep change between values.
            for side in [-1.0, 1.0] {
                let near = shake_noise(42, time + side * 0.001);
                assert!((near - center).abs() < 1e-6);
            }
        }
        assert_ne!(shake_noise(42, 1.0), shake_noise(42, 2.0));
    }
}
