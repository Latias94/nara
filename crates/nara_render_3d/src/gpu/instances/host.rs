use super::*;

impl InstanceTable {
    pub(super) fn resolve_host(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        override_material: Option<&Arc<Material3dAsset>>,
        source: (Variant, bool),
        cast: bool,
        receive: bool,
    ) -> (Host, Option<Arc<Material3dAsset>>) {
        let teleport_generation = entity
            .get::<nara_app::SpatialDiscontinuity>()
            .map_or(0, nara_app::SpatialDiscontinuity::generation);
        let no_shadow_caster = !cast || entity.contains::<NotShadowCaster>();
        let shadow_mobility = entity
            .get::<ShadowMobility3d>()
            .copied()
            .map(ShadowMobility3d::sanitized);
        let no_shadow_receiver = entity.contains::<NotShadowReceiver>() || !receive;
        let no_decal_receiver = entity.contains::<NotDecalReceiver>();
        let base = override_material.cloned().or_else(|| {
            self.material_snapshots
                .resolve(world, &entity.get::<StandardMaterial>()?.0)
        });
        let material_id = (
            entity.id(),
            MaterialVariantKey::for_draw(entity, source.0, source.1),
        );
        let shader = self.descriptor_shaders.resolve(
            world,
            entity,
            base.as_ref(),
            &material_id,
            &mut self.live_materials,
            &self.last_good,
        );
        let material = MaterialInputs::from_entity(world, entity, base.as_ref(), shader);
        // Scene capture follows the last admitted scene-color route. Its replacement can
        // change that route only after the current submission has finished recording.
        let route = MaterialRoute::new(
            &material,
            self.last_good
                .get(&material_id)
                .map(ShaderMaterial3d::options),
        );
        let mut unresolved_lightmap = false;
        let lightmap = if route.pbr && has_lightmaps(world) {
            draw_lightmap(world, entity, &mut unresolved_lightmap).filter(|map| {
                map.uv_rect.is_valid() && map.intensity.is_finite() && map.intensity >= 0.0
            })
        } else {
            None
        };
        (
            Host {
                material_id,
                material: material.key(),
                has_custom_shader: shader.is_some(),
                live_targets: base
                    .as_ref()
                    .is_some_and(|base| base.textures().any(|t| t.target().is_some()))
                    || shader.is_some_and(|shader| shader.textures().any(|t| t.target().is_some())),
                animated_mtoon_uv: shader.is_none()
                    && base.as_ref().is_some_and(|base| {
                        let desc = base.descriptor();
                        desc.shading_model == ShadingModel3d::MToon
                            && desc.mtoon.as_ref().is_some_and(|m| {
                                m.uv_animation_scroll_x_speed != 0.
                                    || m.uv_animation_scroll_y_speed != 0.
                                    || m.uv_animation_rotation_speed != 0.
                            })
                    }),
                detail_tier: shader.map_or_else(
                    || {
                        if base.as_ref().is_some_and(|asset| {
                            asset.descriptor().shading_model == ShadingModel3d::MToon
                        }) {
                            MaterialLayoutTier::MToon
                        } else {
                            MaterialLayoutTier::FullPbr
                        }
                    },
                    |shader| shader.options().tier,
                ),
                route,
                lightmap,
                unresolved_lightmap,
                teleport_generation,
                no_shadow_caster,
                shadow_mobility,
                no_shadow_receiver,
                no_decal_receiver,
            },
            base,
        )
    }

    pub(super) fn finish_materials(&mut self, world: &World) -> Result<(), &'static str> {
        let mut last_multi = None;
        for (order, material) in &self.material_edits {
            let slot = self.order[*order];
            let draw = &mut self.draws[slot];
            if let Some((entity, slot)) = last_multi
                && draw.multi.is_some()
                && draw.entity == entity
            {
                self.materials.retain(slot);
                draw.material = slot;
            } else {
                let entity = world.entity(draw.entity);
                let shader = self.descriptor_shaders.resolve(
                    world,
                    entity,
                    material.as_ref(),
                    &draw.material_id,
                    &mut self.live_materials,
                    &self.last_good,
                );
                let inputs = MaterialInputs::from_entity(world, entity, material.as_ref(), shader);
                draw.material = self.materials.acquire(world, inputs)?;
                last_multi = draw.multi.map(|_| (draw.entity, draw.material));
            }
            let resolved = self.materials.get(draw.material);
            draw.double_sided = resolved.double_sided || draw.uncertain_winding;
            let flags = &mut self.data[slot].flags;
            let impostor = u32::from(resolved.key.is_impostor()) * pod::DRAW_IS_IMPOSTOR;
            if *flags & pod::DRAW_IS_IMPOSTOR != impostor {
                *flags = (*flags & !pod::DRAW_IS_IMPOSTOR) | impostor;
                self.dirty.insert(slot);
            }
        }
        let remapped = self.materials.compact();
        if remapped.is_empty() {
            for index in 0..self.material_edits.len() {
                self.update_surface_index(self.order[self.material_edits[index].0])?;
            }
        } else {
            self.remap_multi_materials(&remapped);
            for slot in 0..self.draws.len() {
                let material = &mut self.draws[slot].material;
                if let Some(&replacement) = remapped.get(material) {
                    *material = replacement;
                }
                self.update_surface_index(slot)?;
            }
        }
        Ok(())
    }
}
