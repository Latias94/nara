//! Project CPU particle and trail segments into the shared painter stream.
use super::*;

pub(super) fn extract_particles(
    scratch: &mut ExtractedSpriteScratch,
    entity: Entity,
    emitter: &ParticleEmitter2d,
    state: &ParticleEmitterState2d,
    global: &GlobalTransform,
    style: SourceStyle,
    capture_image: impl Fn(Handle<ImageAsset>) -> Option<PreparedImageSnapshot>,
) {
    let Some(order) = style.painter(emitter.config.layer, emitter.config.sort_key, None) else {
        return;
    };
    let sort_anchor = style.sort_offset(None).map(|offset| (entity, offset));
    let mut instances = state.render_instances(emitter, global).peekable();
    if let Some(handle) = instances.peek().and_then(|particle| particle.texture) {
        scratch.sprites.pin_image(handle, capture_image);
    }
    scratch.stats.extracted_sprites = scratch
        .stats
        .extracted_sprites
        .saturating_add(u32::try_from(instances.len()).unwrap_or(u32::MAX));
    for particle in instances {
        let region = particle
            .texture_region
            .map_or(TextureUvRect::FULL, TextureUvRect::from_texture_region);
        scratch.sprites.push(ExtractedSprite {
            entity,
            layers: style.layers,
            unlit: style.unlit,
            source_order: scratch.sprites.len() as u64,
            kind: ExtractedSpriteKind::Sprite,
            material: SpriteMaterial {
                texture: particle.texture.map(TextureRef::handle),
                alpha_mode: particle.alpha_mode,
                ..SpriteMaterial::from_color(particle.color)
            },
            normal_map: None,
            material_extension: None,
            texture_region: region,
            world_center: particle.world_center,
            world_x_axis: particle.world_x_axis,
            world_y_axis: particle.world_y_axis,
            color: particle.color,
            layer: order.layer,
            world_z: order.z,
            sort_key: order.sort_key,
            world_sort_y: order.sort_y,
            center_from_entity: None,
            parallax_anchor: particle.parallax_anchor(),
            sort_y_from_entity: sort_anchor,
            pickable: false,
            trail: None,
            normal: if style.has_normal_map {
                super::super::surface::normal_basis(
                    particle.world_x_axis,
                    particle.world_y_axis,
                    region,
                )
            } else {
                SpriteInstance::DEFAULT_NORMAL
            },
            slice_uv: None,
        });
    }
}

pub(super) fn extract_trail(
    scratch: &mut ExtractedSpriteScratch,
    entity: Entity,
    trail: &Trail2d,
    state: &Trail2dState,
    ramps: Option<&Trail2dRamps>,
    style: SourceStyle,
) {
    let Some(order) = style.painter(trail.layer, 0, None) else {
        return;
    };
    for [start, end] in state.segments(trail, ramps) {
        scratch.sprites.push(ExtractedSprite {
            entity,
            layers: style.layers,
            unlit: style.unlit,
            source_order: scratch.sprites.len() as u64,
            kind: ExtractedSpriteKind::Trail,
            material: SpriteMaterial {
                alpha_mode: trail.alpha_mode,
                ..SpriteMaterial::from_color(start.color)
            },
            normal_map: None,
            material_extension: None,
            texture_region: TextureUvRect::FULL,
            world_center: start.center,
            world_x_axis: Vec2::ZERO,
            world_y_axis: Vec2::ZERO,
            color: start.color,
            layer: order.layer,
            world_z: order.z,
            sort_key: order.sort_key,
            world_sort_y: order.sort_y,
            center_from_entity: None,
            parallax_anchor: None,
            sort_y_from_entity: style.sort_offset(None).map(|offset| (entity, offset)),
            pickable: false,
            trail: Some([start, end]),
            normal: SpriteInstance::DEFAULT_NORMAL,
            slice_uv: None,
        });
        scratch.stats.extracted_sprites = scratch.stats.extracted_sprites.saturating_add(1);
    }
}
