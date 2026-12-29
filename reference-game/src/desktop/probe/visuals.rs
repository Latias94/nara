use nara::{
    app::FrameExecutionStart,
    ecs::NonSend,
    physics2d::TilemapColliders2d,
    prelude::*,
    render_core::ExtractedViews,
    render_wgpu::{
        BloomSettings, ScreenFadeSettings, WgpuNativeWorkStats, desktop::DesktopPresentation,
    },
    render2d::{
        material::AlphaMode,
        sprite_render::batching::{QueuedSpriteItems, SpriteBatchKind},
    },
    scene::{TilemapAsset, components::TilemapTerrainIntent},
    ui::Ui,
    window::WindowId,
};

use crate::{
    campaign::{Campaign, Sector},
    desktop::{hud::HudState, presented_game, world::ArenaEffects},
};

const CUES: [&str; 7] = [
    "courier thrust frame",
    "cell breathing",
    "gate tween",
    "courier tail",
    "pickup sparks",
    "camera follow",
    "camera shake",
];
const MIN_QUIET_FRAMES: u32 = 8;
const CAMERA_MOTION_EPSILON: f32 = 0.01;

struct VisualSample {
    cues: [bool; CUES.len()],
    sector_two: Option<SectorTwoSample>,
}

struct SectorTwoSample {
    camera: Entity,
    camera_center: Vec2,
    tilemap_with_bloom_and_particles: bool,
    fade: Option<ScreenFadeSettings>,
    merged_tiles: Option<(usize, usize)>,
}

struct PresentedSectorFrame {
    index: u64,
    camera: Entity,
    camera_center: Vec2,
    quiet_streak: u32,
    buffer_writes: u64,
}

#[derive(Clone, Copy, Default)]
enum FadeEvidence {
    #[default]
    Waiting,
    Visible(u64),
    Cleared {
        visible_at: u64,
        cleared_at: u64,
    },
}

#[derive(Resource, Default)]
pub(super) struct Evidence {
    pending: Option<(u64, VisualSample)>,
    seen: [bool; CUES.len()],
    previous_sector_frame: Option<PresentedSectorFrame>,
    fade: FadeEvidence,
    pub(super) merged_tiles: Option<(usize, usize)>,
    pub(super) quiet_frames: u32,
    pub(super) quiet_buffer_writes: u64,
}

impl Evidence {
    pub(super) fn complete(&self) -> bool {
        self.seen.iter().all(|&observed| observed)
            && self.merged_tiles.is_some()
            && self.fade_frames().is_some()
            && self.quiet_frames >= MIN_QUIET_FRAMES
    }

    pub(super) fn fade_frames(&self) -> Option<(u64, u64)> {
        match self.fade {
            FadeEvidence::Cleared {
                visible_at,
                cleared_at,
            } => Some((visible_at, cleared_at)),
            _ => None,
        }
    }

    pub(super) fn unconfirmed(&self) -> Vec<&'static str> {
        let mut missing = CUES
            .into_iter()
            .zip(self.seen)
            .filter_map(|(cue, observed)| (!observed).then_some(cue))
            .collect::<Vec<_>>();
        if self.merged_tiles.is_none() {
            missing.push("rendered tilemap with merged collision");
        }
        match self.fade {
            FadeEvidence::Waiting => missing.push("visible Sector 2 fade"),
            FadeEvidence::Visible(_) => missing.push("Sector 2 presentation after fade removal"),
            FadeEvidence::Cleared { .. } => {}
        }
        if self.quiet_frames < MIN_QUIET_FRAMES {
            missing.push(
                "8 consecutive Sector 2 presents with moving camera, tilemap, bloom, particles and zero WGPU resource creation",
            );
        }
        missing
    }

    fn confirm_present(&mut self, presented: Option<(u64, WgpuNativeWorkStats)>) {
        // A missing or mismatched receipt interrupts the consecutive run.
        let previous = self.previous_sector_frame.take();
        let (Some((index, sample)), Some((present_index, work))) = (self.pending.take(), presented)
        else {
            return;
        };
        if index != present_index {
            return;
        }
        for (seen, observed) in self.seen.iter_mut().zip(sample.cues) {
            *seen |= observed;
        }
        let Some(sector) = sample.sector_two else {
            return;
        };
        self.merged_tiles = self.merged_tiles.or(sector.merged_tiles);
        match (self.fade, sector.fade) {
            (FadeEvidence::Waiting, Some(fade))
                if fade.alpha.is_finite()
                    && fade.alpha > 0.0
                    && fade.color.a.is_finite()
                    && fade.color.a > 0.0 =>
            {
                self.fade = FadeEvidence::Visible(index);
            }
            (FadeEvidence::Visible(visible_at), None) if index > visible_at => {
                self.fade = FadeEvidence::Cleared {
                    visible_at,
                    cleared_at: index,
                };
            }
            _ => {}
        }

        let mut quiet_streak = 0;
        let mut buffer_writes = 0;
        if let Some(previous) = previous
            && previous.index.checked_add(1) == Some(index)
            && previous.camera == sector.camera
            && previous
                .camera_center
                .distance_squared(sector.camera_center)
                > CAMERA_MOTION_EPSILON * CAMERA_MOTION_EPSILON
            && sector.tilemap_with_bloom_and_particles
            && work.created_texture_calls == 0
            && work.created_buffer_calls == 0
        {
            quiet_streak = previous.quiet_streak + 1;
            buffer_writes = previous
                .buffer_writes
                .saturating_add(work.issued_buffer_write_calls);
            if quiet_streak > self.quiet_frames {
                self.quiet_frames = quiet_streak;
                self.quiet_buffer_writes = buffer_writes;
            }
        }
        self.previous_sector_frame = Some(PresentedSectorFrame {
            index,
            camera: sector.camera,
            camera_center: sector.camera_center,
            quiet_streak,
            buffer_writes,
        });
    }
}

type PostProcessProbeQuery<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static BloomSettings>,
        Option<&'static ScreenFadeSettings>,
    ),
>;

type TilemapProbeQuery<'w, 's> = Query<
    'w,
    's,
    (
        Ref<'static, TilemapSource>,
        &'static TilemapAsset,
        &'static TilemapColliders2d,
        Option<&'static TilemapTerrainIntent>,
        Option<&'static TilemapMutationLog>,
    ),
>;

pub(super) fn observe(
    (presentation, ui, hud, time): (
        Res<DesktopPresentation>,
        NonSend<Ui>,
        Res<HudState>,
        Res<FrameExecutionStart>,
    ),
    (effects, campaign): (Res<ArenaEffects>, Res<Campaign>),
    (views, sprites, post): (
        Res<ExtractedViews>,
        Res<QueuedSpriteItems>,
        PostProcessProbeQuery<'_, '_>,
    ),
    (animations, tweens, shakes): (
        Query<(&AnimationPlayer, &Transform)>,
        Query<&Tween2d>,
        Query<&CameraShakeState>,
    ),
    maps: TilemapProbeQuery<'_, '_>,
    (tilesets, compounds): (Res<Assets<TileSetAsset>>, Query<&CompoundCollider2d>),
    mut evidence: ResMut<Evidence>,
) {
    // Desktop presentation of an extracted frame is reported after Last has run.
    evidence.confirm_present(
        presented_game(&presentation, ui.presentation(hud.id()))
            .map(|(frame, _)| (frame.frame_index, frame.work)),
    );

    let view = views
        .as_slice()
        .iter()
        .enumerate()
        .find_map(|(index, view)| {
            let mapping = view.mapping_2d()?;
            (Some(view.camera_entity) == effects.camera
                && view.target.window_id(None) == Some(WindowId::PRIMARY))
            .then_some((index, view, mapping))
        });
    let camera_follow =
        view.is_some_and(|(_, _, mapping)| mapping.clip_to_world(Vec2::ZERO).x > 30.0);
    let camera_shake = view.is_some_and(|(_, view, mapping)| {
        shakes
            .get(view.camera_entity)
            .is_ok_and(|shake| shake.trauma() > 0.0)
            && mapping.clip_to_world_matrix().x_axis.y.abs() > 0.1
    });
    let mut courier = false;
    let mut breathing = false;
    let mut gate = false;
    let mut tail = false;
    let mut sparks = false;
    let mut tilemap = None;
    for sprite in sprites
        .as_slice()
        .iter()
        .filter(|sprite| view.is_some_and(|(index, _, _)| sprite.view_index == index))
    {
        if Some(sprite.entity) == effects.pilot {
            courier |= sprite.image.is_some() && sprite.instance.uv.min.x == 0.5;
        }
        if animations
            .get(sprite.entity)
            .is_ok_and(|(animation, pose)| {
                animation.is_playing() && animation.error().is_none() && pose.scale.x > 1.06
            })
        {
            breathing |= sprite.image.is_some();
        }
        if Some(sprite.entity) == effects.gate {
            gate |= sprite.instance.color.g > 0.8
                && tweens
                    .get(sprite.entity)
                    .is_ok_and(|tween| tween.is_finished() && tween.error().is_none());
        }
        if sprite.material.alpha_mode == AlphaMode::Blend(nara::asset::BlendMode::Additive)
            && sprite.instance.color.a > 0.0
        {
            tail |= Some(sprite.entity) == effects.tail;
            sparks |= effects.cells.contains(&Some(sprite.entity));
        }
        if sprite.image.is_some() && sprite.kind == SpriteBatchKind::Tilemap {
            tilemap = Some(sprite.entity);
        }
    }
    let merged_tiles = if campaign.sector == Sector::Two && evidence.merged_tiles.is_none() {
        tilemap.and_then(|tilemap| {
            let (source, asset, colliders, intent, log) = maps.get(tilemap).ok()?;
            let solid = if let Some(log) = log {
                log.snapshot().solid_count()
            } else {
                let (tileset, _) = asset.ready(&source, &tilesets)?;
                let tileset = tilesets.get(tileset)?;
                source
                    .cells
                    .0
                    .iter()
                    .enumerate()
                    .filter(|&(index, &cell)| {
                        let terrain = intent.and_then(|plane| plane.terrain_at(index));
                        tileset
                            .logical_collision(terrain, cell)
                            .is_some_and(|tile| tile.solid && !tile.one_way)
                    })
                    .count()
            };
            let rectangles = colliders
                .entities()
                .iter()
                .filter_map(|&entity| compounds.get(entity).ok())
                .map(|shape| shape.boxes().len())
                .sum::<usize>();
            (rectangles > 0 && rectangles * 4 <= solid).then_some((rectangles, solid))
        })
    } else {
        None
    };
    let sector_two = view
        .filter(|_| campaign.sector == Sector::Two)
        .map(|(_, view, mapping)| {
            let (bloom, fade) = post.get(view.camera_entity).unwrap_or_default();
            SectorTwoSample {
                camera: view.camera_entity,
                camera_center: mapping.clip_to_world(Vec2::ZERO),
                tilemap_with_bloom_and_particles: tilemap.is_some()
                    && (tail || sparks)
                    && bloom
                        .is_some_and(|bloom| bloom.intensity.is_finite() && bloom.intensity > 0.0),
                fade: fade.copied(),
                merged_tiles,
            }
        });
    evidence.pending = Some((
        time.frame(),
        VisualSample {
            cues: [
                courier,
                breathing,
                gate,
                tail,
                sparks,
                camera_follow,
                camera_shake,
            ],
            sector_two,
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn confirm(
        evidence: &mut Evidence,
        index: u64,
        fade: Option<ScreenFadeSettings>,
        presented: Option<u64>,
    ) {
        evidence.pending = Some((
            index,
            VisualSample {
                cues: [true; CUES.len()],
                sector_two: Some(SectorTwoSample {
                    camera: Entity::PLACEHOLDER,
                    camera_center: Vec2::new(index as f32, 0.0),
                    tilemap_with_bloom_and_particles: true,
                    fade,
                    merged_tiles: Some((1, 4)),
                }),
            },
        ));
        evidence.confirm_present(presented.map(|index| (index, WgpuNativeWorkStats::default())));
    }

    #[test]
    fn stale_presentation_breaks_the_steady_run() {
        let mut evidence = Evidence::default();
        for index in 1..=5 {
            confirm(&mut evidence, index, None, Some(index));
        }
        confirm(&mut evidence, 6, None, Some(5));
        for index in 7..=11 {
            confirm(&mut evidence, index, None, Some(index));
        }
        assert_eq!(evidence.quiet_frames, 4);
        for index in 12..=15 {
            confirm(&mut evidence, index, None, Some(index));
        }
        assert_eq!(evidence.quiet_frames, 8);
    }

    #[test]
    fn fade_requires_visible_then_absent_on_matched_presents() {
        let mut evidence = Evidence::default();
        let visible = ScreenFadeSettings {
            enabled: true,
            color: Color::rgb(0.01, 0.02, 0.03),
            alpha: 0.5,
        };
        confirm(&mut evidence, 1, Some(visible), None);
        confirm(&mut evidence, 2, None, Some(2));
        assert_eq!(evidence.fade_frames(), None);

        confirm(&mut evidence, 3, Some(visible), Some(3));
        let transparent = ScreenFadeSettings {
            alpha: 0.0,
            ..visible
        };
        confirm(&mut evidence, 4, Some(transparent), Some(4));
        confirm(&mut evidence, 5, None, Some(4));
        assert_eq!(evidence.fade_frames(), None);

        confirm(&mut evidence, 6, None, Some(6));
        assert_eq!(evidence.fade_frames(), Some((3, 6)));
    }
}
