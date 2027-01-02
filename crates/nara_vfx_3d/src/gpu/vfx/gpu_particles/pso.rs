use super::*;

impl GpuParticles {
    pub(super) fn particle_recipes(
        &self,
        view: &nara_render_3d::EffectPsoView3d,
        out: &mut Vec<nara_render_3d::EffectPsoRecipeKey3d>,
    ) {
        use nara_render_3d::{EffectPsoPassKind as Pass, EffectPsoRecipeKey3d as Key};
        let mut add = |pass, variant| {
            let key = Key {
                owner: OWNER,
                pass,
                view: *view,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        };
        for emitter in &self.emitters {
            let o = emitter.options;
            for i in 0..8 {
                add(Pass::Compute, i);
            }
            if o.trail.is_some() {
                for &i in trails::stages(emitter.settings.blend) {
                    add(Pass::Compute, i as u64);
                }
            }
            let geometry = match emitter.geometry {
                ParticleGeometry::Billboard => 0,
                ParticleGeometry::Mesh(_) => 1,
                ParticleGeometry::Atlas(_) => 2,
            };
            for geom in [Some(geometry), o.trail.map(|_| 3)].into_iter().flatten() {
                let variant = geom
                    | (u64::from(o.lit) << 2)
                    | (u64::from(emitter.settings.blend == VfxBlendMode::Additive) << 3);
                add(Pass::AfterTransparent, variant);
                if o.reactive {
                    add(Pass::ReactiveMask, geom);
                }
            }
        }
    }
    pub(super) fn prewarm_particles(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        recipe: &nara_render_3d::EffectPsoRecipeKey3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::{EffectPsoPassKind as Pass, PsoPrewarmOutcome as Result};
        if recipe.owner != OWNER
            || (recipe.pass != Pass::Compute && !matches!(recipe.view.sample_count, 1 | 4))
        {
            return Result::Unsupported;
        }
        if self
            .device
            .gpu
            .as_ref()
            .is_some_and(|g| g.device_state.stale(ctx.device, None))
        {
            self.device.gpu = None;
            self.device.resolved_meshes.clear();
        }
        if self.device.gpu.is_none() && !ctx.allow_dispatch {
            return Result::Pending;
        }
        let gpu = self.device.gpu.get_or_insert_with(|| {
            DeviceParticles::new(ctx.device, ctx.pipeline_cache, self.gpu_limit)
        });
        let v = recipe.variant;
        if recipe.pass == Pass::Compute {
            if v >= COMPUTE.len() as u64 {
                return Result::Unsupported;
            }
            let i = v as usize;
            let cache_hit = gpu.compute[i].is_some();
            if !ctx.allow_dispatch && !cache_hit {
                return Result::Pending;
            }
            if gpu.ensure_compute(i, ctx.device.into()).is_err() {
                return Result::Unsupported;
            }
            return Result::Resident { cache_hit };
        }
        if !matches!(recipe.pass, Pass::AfterTransparent | Pass::ReactiveMask) || v >= 16 {
            return Result::Unsupported;
        }
        let geometry = match v & 3 {
            0 => DrawGeometry::Billboard,
            1 => DrawGeometry::Mesh,
            2 => DrawGeometry::Atlas,
            _ => DrawGeometry::Ribbon,
        };
        let mut key = DrawKey {
            format: recipe.view.color_format,
            depth: recipe
                .view
                .depth_format
                .unwrap_or(wgpu::TextureFormat::Depth32Float),
            samples: recipe.view.sample_count,
            blend: if v & 8 != 0 {
                VfxBlendMode::Additive
            } else {
                VfxBlendMode::Alpha
            },
            geometry,
            lit: v & 4 != 0,
            mask: false,
        };
        if recipe.pass == Pass::ReactiveMask {
            key = key.mask_key();
        }
        if gpu.draws.contains_key(&key) {
            return Result::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return Result::Pending;
        }
        if key.admit(ctx.device.into()).is_err()
            || gpu
                .ensure_draw_group(ctx.device.into(), geometry == DrawGeometry::Ribbon)
                .is_err()
        {
            return Result::Unsupported;
        }
        let group = if geometry == DrawGeometry::Ribbon {
            gpu.ribbon_layout.as_ref().expect("admitted ribbon layout")
        } else {
            gpu.draw_layout.as_ref().expect("admitted draw layout")
        };
        let scene = if key.lit {
            let Some(layout) = ctx.scene_lighting_layout else {
                return Result::Unsupported;
            };
            layout
        } else {
            gpu.fog_layout.as_ref().expect("admitted fog layout")
        };
        gpu.draws.insert(
            key,
            key.pipeline(ctx.device, gpu.shader(), group, scene, ctx.pipeline_cache),
        );
        Result::Resident { cache_hit: false }
    }
}
