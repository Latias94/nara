use std::time::Duration;

use nara_core::{Color, Quat, Vec2, Vec3};
use nara_reflect::{ComponentFieldPath, Schema};

use super::{Tween2d, Tween3d, TweenCore, TweenId, TweenRepeat};
use crate::{Easing, KeyframeValue, PropertyAnimationError, SPRITE_COMPONENT_ID, SimClock};
use nara_scene::spatial::{RenderOrder2d, Transform};

impl Tween2d {
    #[must_use]
    pub fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            core: TweenCore::new(duration, easing),
            clock: SimClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.core.delay = delay;
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: SimClock) -> Self {
        self.clock = clock;
        self.core.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.core.repeat = repeat;
        self
    }

    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.core.set_speed(speed);
        self
    }

    #[must_use]
    pub fn with_translation(self, from: Vec2, to: Vec2) -> Self {
        self.with_xy_fields("translation", from, to)
    }

    #[must_use]
    pub fn with_scale(self, from: Vec2, to: Vec2) -> Self {
        self.with_xy_fields("scale", from, to)
    }

    fn with_xy_fields(self, field: &'static str, from: Vec2, to: Vec2) -> Self {
        [("x", from.x, to.x), ("y", from.y, to.y)].into_iter().fold(
            self,
            |tween, (axis, from, to)| {
                tween.with_field_path(
                    Transform::COMPONENT_ID,
                    ComponentFieldPath::from_fields([field, axis]),
                    KeyframeValue::F32(from),
                    KeyframeValue::F32(to),
                )
            },
        )
    }

    #[must_use]
    pub fn with_rotation(self, from: f32, to: f32) -> Self {
        self.with_property(
            Transform::COMPONENT_ID,
            "rotation_z",
            KeyframeValue::F32(from),
            KeyframeValue::F32(to),
        )
    }

    #[must_use]
    pub fn with_sub_order(self, from: f32, to: f32) -> Self {
        self.with_property(
            RenderOrder2d::COMPONENT_ID,
            "sub_order",
            KeyframeValue::F32(from),
            KeyframeValue::F32(to),
        )
    }

    /// Interpolates the tint of a runtime sprite when its renderer has registered a typed writer.
    #[must_use]
    pub fn with_tint(self, from: Color, to: Color) -> Self {
        self.with_property(
            SPRITE_COMPONENT_ID,
            "tint",
            KeyframeValue::Color(from),
            KeyframeValue::Color(to),
        )
    }

    /// Animates a semantic shader field using the renderer's registered property writer.
    #[must_use]
    pub fn with_material_parameter(
        self,
        name: impl Into<String>,
        from: impl Into<KeyframeValue>,
        to: impl Into<KeyframeValue>,
    ) -> Self {
        self.with_material_target(crate::material_parameter_path(name), from, to)
    }

    /// Accepts a material target or its canonical component field path.
    #[must_use]
    pub fn with_material_target(
        self,
        target: impl Into<ComponentFieldPath>,
        from: impl Into<KeyframeValue>,
        to: impl Into<KeyframeValue>,
    ) -> Self {
        self.with_field_path(
            crate::MATERIAL_ANIMATION_COMPONENT_ID,
            target.into(),
            from.into(),
            to.into(),
        )
    }

    #[must_use]
    pub fn with_material_base_color(self, from: Color, to: Color) -> Self {
        self.with_material_target(crate::material_base_color_path(), from, to)
    }

    /// Interpolates any registered component field path supported by [`PropertyAppliers`](crate::PropertyAppliers) or
    /// `SceneRegistry`.
    #[must_use]
    pub fn with_property(
        mut self,
        component: &'static str,
        field: &'static str,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(
            component,
            ComponentFieldPath::from_fields([field]),
            from,
            to,
        );
        self
    }

    /// Interpolates a nested component field path (e.g. `"translation.x"` or `"weights[0]"`).
    #[must_use]
    pub fn with_field_path(
        mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(component, path, from, to);
        self
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.core.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.core.paused
    }

    pub fn pause(&mut self) {
        self.core.paused = true;
    }

    pub fn resume(&mut self) {
        self.core.paused = false;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.core.paused = paused;
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.core.elapsed
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.core.duration
    }

    #[must_use]
    pub fn progress(&self) -> f32 {
        self.core.normalized_progress()
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.core.error.as_ref()
    }

    pub fn restart(&mut self) {
        self.core.life.restart(self.clock);
        self.core.reset_progress();
    }

    /// Assigned by the World on the first update of this run.
    #[must_use]
    pub const fn id(&self) -> Option<TweenId> {
        self.core.life.id
    }

    /// Stops this run and queues a cancellation for the tween schedule.
    pub fn cancel(&mut self) {
        self.core.life.cancel(self.clock);
    }
}

impl Tween3d {
    #[must_use]
    pub fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            core: TweenCore::new(duration, easing),
            clock: SimClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.core.delay = delay;
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: SimClock) -> Self {
        self.clock = clock;
        self.core.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.core.repeat = repeat;
        self
    }

    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.core.set_speed(speed);
        self
    }

    #[must_use]
    pub fn with_translation(self, from: Vec3, to: Vec3) -> Self {
        self.with_property(
            Transform::COMPONENT_ID,
            "translation",
            KeyframeValue::Vec3(from),
            KeyframeValue::Vec3(to),
        )
    }

    /// Animates a semantic shader field using the renderer's registered property writer.
    #[must_use]
    pub fn with_material_parameter(
        self,
        name: impl Into<String>,
        from: impl Into<KeyframeValue>,
        to: impl Into<KeyframeValue>,
    ) -> Self {
        self.with_material_target(crate::material_parameter_path(name), from, to)
    }

    /// Accepts a material target or its canonical component field path.
    #[must_use]
    pub fn with_material_target(
        self,
        target: impl Into<ComponentFieldPath>,
        from: impl Into<KeyframeValue>,
        to: impl Into<KeyframeValue>,
    ) -> Self {
        self.with_field_path(
            crate::MATERIAL_ANIMATION_COMPONENT_ID,
            target.into(),
            from.into(),
            to.into(),
        )
    }

    #[must_use]
    pub fn with_material_base_color(self, from: Color, to: Color) -> Self {
        self.with_material_target(crate::material_base_color_path(), from, to)
    }

    #[must_use]
    pub fn with_material_emissive(self, from: Color, to: Color) -> Self {
        self.with_material_target(crate::material_emissive_path(), from, to)
    }

    #[must_use]
    pub fn with_material_metallic(self, from: f32, to: f32) -> Self {
        self.with_material_target(crate::material_metallic_path(), from, to)
    }

    #[must_use]
    pub fn with_material_roughness(self, from: f32, to: f32) -> Self {
        self.with_material_target(crate::material_roughness_path(), from, to)
    }

    /// Interpolates 3D orientation using shortest-arc spherical linear interpolation.
    #[must_use]
    pub fn with_rotation(self, from: Quat, to: Quat) -> Self {
        let norm = |q: Quat| {
            let channels = nara_core::Vec4::from(q);
            let max = channels.abs().max_element();
            if channels.is_finite() && max > 0.0 {
                Quat::from_array((channels / max).normalize().to_array())
            } else {
                Quat::IDENTITY
            }
        };
        self.with_property(
            Transform::COMPONENT_ID,
            "rotation",
            KeyframeValue::Quat(norm(from)),
            KeyframeValue::Quat(norm(to)),
        )
    }

    #[must_use]
    pub fn with_scale(self, from: Vec3, to: Vec3) -> Self {
        self.with_property(
            Transform::COMPONENT_ID,
            "scale",
            KeyframeValue::Vec3(from),
            KeyframeValue::Vec3(to),
        )
    }

    #[must_use]
    pub fn with_property(
        mut self,
        component: &'static str,
        field: &'static str,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(
            component,
            ComponentFieldPath::from_fields([field]),
            from,
            to,
        );
        self
    }

    #[must_use]
    pub fn with_field_path(
        mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(component, path, from, to);
        self
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.core.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.core.paused
    }

    pub fn pause(&mut self) {
        self.core.paused = true;
    }

    pub fn resume(&mut self) {
        self.core.paused = false;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.core.paused = paused;
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.core.elapsed
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.core.duration
    }

    #[must_use]
    pub fn progress(&self) -> f32 {
        self.core.normalized_progress()
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.core.error.as_ref()
    }

    pub fn restart(&mut self) {
        self.core.life.restart(self.clock);
        self.core.reset_progress();
    }

    /// Assigned by the World on the first update of this run.
    #[must_use]
    pub const fn id(&self) -> Option<TweenId> {
        self.core.life.id
    }

    /// Stops this run and queues a cancellation for the tween schedule.
    pub fn cancel(&mut self) {
        self.core.life.cancel(self.clock);
    }
}
