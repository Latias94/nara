use super::{
    DrawLayer, DrawPass, MaterialLayoutTier, MeshPipeline, PassPipeline, PbrSpecialization,
};
use crate::gpu::{scene::Scene, shadows};

/// Inputs shared by recording, material admission and cooked manifest expansion.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::gpu) struct MeshPsoDemand {
    pub(super) mesh: MeshPipeline,
    pub(super) pass: DrawPass,
    pub(super) transmission: bool,
    pub(super) transparent_with_z_write: bool,
    pub(super) wireframe: bool,
    pub(super) cloud: bool,
    pub(super) view_reflected: bool,
    pub(super) indirect_lod_dither: bool,
    pub(super) occluded: bool,
}

pub(in crate::gpu) struct PassVariants {
    pub(in crate::gpu) key: MeshPipeline,
    pub(in crate::gpu) primary: PassPipeline,
    layer: DrawLayer,
}

impl MeshPsoDemand {
    pub(in crate::gpu) fn for_draw(
        scene: &Scene,
        (index, draw): (usize, &crate::gpu::instances::Draw),
        pass: DrawPass,
        (wireframe, cloud, view_reflected): (bool, bool, bool),
        indirect: bool,
    ) -> Self {
        let material = scene.instances.materials.get(draw.material);
        Self {
            mesh: MeshPipeline {
                indirect,
                ..MeshPipeline::for_draw(draw, material.alpha)
            },
            pass,
            wireframe,
            cloud,
            view_reflected,
            transmission: draw.route.stock_transmission,
            transparent_with_z_write: material.transparent_with_z_write(),
            occluded: matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true),
            indirect_lod_dither: indirect
                && draw
                    .multi
                    .is_some_and(|m| m.lod_count > 0 || m.max_distance > 0.)
                && scene.instances.multi_lod_params(draw.entity).1 > 0.0,
        }
    }

    pub(in crate::gpu) fn with_stream(mut self, stream: super::VertexStream) -> Self {
        self.mesh.stream = stream;
        self
    }

    pub(in crate::gpu) fn resolve(self, scene_color: bool) -> PassVariants {
        let layer = DrawLayer::for_material(
            self.mesh.alpha,
            scene_color,
            self.transparent_with_z_write,
            self.wireframe,
        );
        let shadow = matches!(self.pass, DrawPass::Shadow);
        let mut key = self.mesh.for_view(self.view_reflected && !shadow);
        key.indirect &= match self.pass {
            DrawPass::Scene(..) => layer == DrawLayer::Opaque,
            DrawPass::Depth(_, false)
            | DrawPass::Motion(_, false)
            | DrawPass::SurfaceReplay(..)
            | DrawPass::MToonOutline(_, _, DrawLayer::Opaque)
            | DrawPass::XRaySilhouette(..)
            | DrawPass::BloomMask(..)
            | DrawPass::Shadow => true,
            _ => false,
        };
        if shadow {
            key.alpha = shadows::coverage_alpha(key.alpha, self.transmission);
        } else if key.indirect && self.indirect_lod_dither {
            key.dithered = true;
        }
        let primary =
            PassPipeline::new(self.pass, key, self.occluded, layer).with_cloud(self.cloud);
        PassVariants {
            key,
            primary,
            layer,
        }
    }
}

impl PassVariants {
    /// A live material's tier is chosen later, after promotion or stock fallback.
    /// Cooked demand also covers solid casters when only the camera pass fades.
    pub(super) fn visit(
        self,
        spec: PbrSpecialization,
        cooked_tier: Option<MaterialLayoutTier>,
        mut emit: impl FnMut(PassPipeline),
    ) {
        if matches!(self.primary, PassPipeline::Depth(..)) && self.layer != DrawLayer::Opaque {
            return;
        }
        let pass = self.primary.specialized(spec);
        emit(cooked_tier.map_or(pass, |tier| pass.for_tier(tier)));
        if let PassPipeline::Shadow(mut caster) = pass {
            // The atlas may exhaust its indirect budget independently of the main view.
            if caster.indirect {
                emit(PassPipeline::Shadow(MeshPipeline {
                    indirect: false,
                    ..caster
                }));
            }
            if cooked_tier.is_some() && caster.dithered {
                caster.dithered = false;
                emit(PassPipeline::Shadow(caster));
                if caster.indirect {
                    caster.indirect = false;
                    emit(PassPipeline::Shadow(caster));
                }
            }
        }
    }
}
