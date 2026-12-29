//! The enamel, silk and gilt share one vertex-coloured surface per character.
use super::*;
use nara::asset::model::{
    Material3dAsset, Material3dDescriptor, TextureUvSet, UvTransform2d, VertexSkin,
};
use nara::texture_gen::Canvas2d;
use std::f32::consts::FRAC_PI_2;

pub const WHITE: u32 = 0xfff5db;
pub const GOLD: u32 = 0xffb839;
pub const RED: u32 = 0xf12646;
pub const BLUE: u32 = 0x2047a2;
pub const NIGHT: u32 = 0x14132f;
pub const JADE: u32 = 0x37fff0;

pub fn tint(hex: u32) -> Vec4 {
    let c = Color::from_srgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255);
    Vec4::new(c.r, c.g, c.b, 1.)
}

#[derive(Component, Copy, Clone, PartialEq)]
pub enum Paint {
    Hero,
    Guard,
    Court,
    Sky,
}

pub fn material(role: Paint, night: bool, ink: bool) -> DemoResult<StandardMaterial> {
    if role == Paint::Sky {
        return crate::terrace::sky(night);
    }
    let hero = role == Paint::Hero;
    let mut toon = MToonDescriptor {
        shade_color: if night {
            LinearRgb::new(0.24, 0.15, 0.54)
        } else {
            LinearRgb::new(0.32, 0.39, 0.72)
        },
        shading_shift: if night { -0.19 } else { 0.055 },
        shading_toony: 0.965,
        ..Default::default()
    };
    if hero {
        let mut studio = Canvas2d::new(128, 128)?;
        studio.fill_fn(|x, y| {
            let u = x as f32 / 64. - 1.;
            let w = y as f32 / 64. - 1.;
            let key = (-12. * (u + 0.48).powi(2) - 76. * (w + 0.48 - 0.25 * u).powi(2)).exp();
            let edge = (-120. * (u - 0.74).powi(2) - 9. * (w - 0.14).powi(2)).exp();
            Color::rgb(key, key * 0.83 + edge * 0.42, key * 0.42 + edge)
        });
        toon.matcap_texture = Some(TextureBinding3d {
            texture: TextureRef::inline(studio.into_image_asset(ImageColorSpace::Srgb)?),
            sampler: SamplerDescriptor::LINEAR_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        });
        toon.matcap_color = LinearRgb::new(0.65, 0.68, 0.84);
        toon.parametric_rim_color = if night {
            LinearRgb::new(0.26, 0.86, 1.8)
        } else {
            LinearRgb::new(0.67, 0.36, 0.16)
        };
        toon.parametric_rim_fresnel_power = if night { 2.6 } else { 4. };
        toon.rim_lighting_mix = 0.08;
    }
    // A nonzero width selects the native MToonOutline inverted-hull pass.
    if ink && role != Paint::Guard {
        toon.outline_width_mode = MToonOutlineWidthMode::WorldCoordinates;
        toon.outline_width_factor = if hero { 0.011 } else { 0.009 };
        toon.outline_color = LinearRgb::new(0.012, 0.007, 0.043);
        toon.outline_lighting_mix = 0.05;
    }
    Ok(StandardMaterial::from_asset(Material3dAsset::new(
        Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            use_vertex_colors: true,
            mtoon: Some(Box::new(toon)),
            ..Default::default()
        },
    )?))
}

#[derive(Default)]
pub struct Model {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    colors: Vec<Vec4>,
    skin: Vec<VertexSkin>,
    indices: Vec<u32>,
}
impl Model {
    pub fn add(&mut self, mesh: &MeshAsset, joint: u16, color: u32, p: Vec3, size: Vec3, q: Quat) {
        let base = self.positions.len() as u32;
        let normals = mesh
            .attributes()
            .normals
            .as_ref()
            .expect("stock primitive normals");
        for (&point, &normal) in mesh.positions().iter().zip(normals) {
            self.positions.push(p + q * (point * size));
            self.normals.push(q * (normal / size).normalize());
            self.colors.push(tint(color));
            self.skin.push(VertexSkin {
                joints: [joint, 0, 0, 0],
                weights: [1., 0., 0., 0.],
            });
        }
        self.indices.extend(mesh.indices().iter().map(|i| base + i));
    }
    pub fn finish(self, skinned: bool) -> DemoResult<Arc<MeshAsset>> {
        let attributes = MeshAttributes {
            normals: Some(self.normals),
            colors: Some(self.colors),
            skin: skinned.then_some(self.skin),
            ..Default::default()
        };
        Ok(Arc::new(MeshAsset::new(
            self.positions,
            self.indices,
            attributes,
        )?))
    }
}

pub fn knight(hero: bool) -> DemoResult<Arc<MeshAsset>> {
    let mut model = Model::default();
    let segments = if hero { 24 } else { 5 };
    let drum = geo::cylinder(0.5, 1., segments)?;
    let blade = geo::cone(0.5, 1., if hero { 8 } else { 4 })?;
    let orb = geo::sphere(0.5, segments, if hero { 16 } else { 3 })?;
    let slab = geo::cuboid(Vec3::ONE)?;
    let mut part = |shape: &MeshAsset, j, c, p: [f32; 3], size: [f32; 3], angle: f32| {
        model.add(
            shape,
            j,
            c,
            p.into(),
            size.into(),
            Quat::from_rotation_z(angle),
        );
    };
    let tunic = if hero { BLUE } else { WHITE };
    part(&drum, 7, tunic, [0., 1.32, 0.], [0.43, 0.54, 0.31], 0.);
    part(&blade, 0, tunic, [0., 1.16, 0.], [0.77, 0.62, 0.46], 0.);
    part(&orb, 8, WHITE, [0., 1.88, 0.], [0.59, 0.59, 0.54], 0.);
    part(
        &orb,
        8,
        NIGHT,
        [0., 1.856, 0.107],
        [0.555, 0.392, 0.401],
        0.,
    );
    part(
        &blade,
        8,
        if hero { RED } else { GOLD },
        [0., 2.24, -0.05],
        [0.16, 0.48, 0.27],
        -0.17,
    );
    for s in [-1., 1.] {
        let (leg, arm) = if s < 0. { (1, 9) } else { (4, 11) };
        let x = s * 0.15;
        part(&drum, leg, NIGHT, [x, 0.77, 0.], [0.175, 0.53, 0.18], 0.);
        part(
            &drum,
            leg + 1,
            if hero { WHITE } else { NIGHT },
            [x, 0.32, 0.],
            [0.166, 0.43, 0.173],
            0.,
        );
        part(
            &orb,
            leg + 2,
            NIGHT,
            [x, 0.082, 0.044],
            [0.195, 0.17, 0.334],
            0.,
        );
        part(
            &drum,
            arm,
            tunic,
            [s * 0.29, 1.4, 0.],
            [0.156, 0.32, 0.16],
            0.,
        );
        let forearm = if s < 0. { 10 } else { arm };
        part(
            &drum,
            forearm,
            WHITE,
            [s * 0.29, 1.126, 0.],
            [0.16, 0.28, 0.168],
            0.,
        );
        part(&orb, arm, GOLD, [s * 0.29, 1.54, 0.], [0.3, 0.21, 0.36], 0.);
        if !hero {
            continue;
        }
        part(
            &orb,
            forearm,
            NIGHT,
            [s * 0.29, 0.957, 0.01],
            [0.174, 0.192, 0.198],
            0.,
        );
        for (j, y, r) in [
            (leg + 1, 0.482, 0.195),
            (leg + 2, 0.144, 0.192),
            (forearm, 1.21, 0.17),
            (forearm, 1.014, 0.17),
        ] {
            part(
                &drum,
                j,
                GOLD,
                [if j == forearm { s * 0.29 } else { x }, y, 0.],
                [r, 0.054, r],
                0.,
            );
        }
        part(
            &orb,
            leg + 1,
            BLUE,
            [x, 0.53, 0.05],
            [0.195, 0.21, 0.139],
            0.,
        );
        part(
            &slab,
            leg + 1,
            GOLD,
            [x, 0.53, 0.124],
            [0.079, 0.079, 0.016],
            TAU / 8.,
        );
        part(
            &blade,
            arm,
            WHITE,
            [s * 0.341, 1.553, 0.],
            [0.26, 0.285, 0.31],
            -s * 0.85,
        );
        part(
            &orb,
            7,
            WHITE,
            [s * 0.078, 1.403, 0.049],
            [0.286, 0.34, 0.28],
            -s * 0.25,
        );
        part(
            &slab,
            7,
            GOLD,
            [s * 0.1, 1.38, 0.188],
            [0.245, 0.035, 0.032],
            s * 0.52,
        );
        part(
            &orb,
            8,
            JADE,
            [s * 0.102, 1.85, 0.294],
            [0.108, 0.05, 0.044],
            s * 0.26,
        );
        part(
            &orb,
            8,
            GOLD,
            [s * 0.269, 1.884, 0.031],
            [0.137, 0.25, 0.23],
            0.,
        );
        for k in 0..3 {
            let f = k as f32;
            part(
                &blade,
                8,
                if k == 0 { GOLD } else { WHITE },
                [s * (0.326 + 0.038 * f), 2.045 - 0.067 * f, 0.028],
                [0.131, 0.51 - 0.065 * f, 0.119],
                -s * (0.46 + f * 0.36),
            );
        }
        part(
            &slab,
            8,
            GOLD,
            [s * 0.125, 1.987, 0.252],
            [0.267, 0.04, 0.038],
            s * 0.32,
        );
        part(
            &blade,
            0,
            WHITE,
            [s * 0.27, 1.092, 0.037],
            [0.216, 0.44, 0.396],
            s * 0.27,
        );
    }
    if hero {
        part(&drum, 7, NIGHT, [0., 1.136, 0.], [0.472, 0.112, 0.36], 0.);
        part(&orb, 7, RED, [0., 1.619, 0.], [0.63, 0.21, 0.505], 0.);
        part(
            &orb,
            7,
            RED,
            [0., 1.558, 0.09],
            [0.485, 0.184, 0.338],
            -0.19,
        );
        for (j, y, z, w) in [
            (7, 1.14, 0.193, 0.107),
            (7, 1.519, 0.264, 0.12),
            (8, 2., 0.278, 0.123),
        ] {
            part(&slab, j, GOLD, [0., y, z], [w, w, 0.029], TAU / 8.);
            part(
                &slab,
                j,
                JADE,
                [0., y, z + 0.02],
                [w * 0.61, w * 0.61, 0.024],
                TAU / 8.,
            );
        }
        // Offset the grip so the spear clears the crest even on the salute.
        let axis = Quat::from_rotation_z(-0.61) * Quat::from_rotation_x(0.24);
        let grip = v(0.29, 0.957, 0.045);
        let mut lance = |shape: &MeshAsset, color, y, z, size| {
            model.add(shape, 11, color, grip + axis * v(0., y, z), size, axis);
        };
        lance(&drum, NIGHT, 0.22, 0., v(0.045, 2.05, 0.045));
        for y in [-0.78, -0.17, 0.12, 0.96, 1.12] {
            lance(&drum, GOLD, y, 0., v(0.068, 0.092, 0.068));
        }
        lance(&blade, GOLD, 1.35, 0., v(0.215, 0.54, 0.102));
        lance(&blade, JADE, 1.318, 0.042, v(0.097, 0.38, 0.065));
        let ring = geo::torus(0.157, 0.02, 32, 6)?;
        model.add(
            &ring,
            11,
            GOLD,
            grip + axis * Vec3::Y * 1.115,
            Vec3::ONE,
            axis * Quat::from_rotation_x(FRAC_PI_2),
        );
        scarf(&mut model)?;
    }
    model.finish(true)
}

// Blend across three links so the two hems remain continuous even at full swing.
fn scarf(model: &mut Model) -> DemoResult {
    let fabric = geo::parametric_grid(48, 24, false, false, |u, t| {
        let height = 1. - 2. * t;
        let notch = u.powi(12) * (1. - height.abs()) * 0.19;
        motion::bind(12)
            + v(
                -1.58 * u + notch,
                -0.11 * (TAU * u).sin() + height * (0.105 + 0.046 * u),
                -0.42 * u + 0.038 * (TAU * (u + t)).sin(),
            )
    })?;
    let base = model.positions.len() as u32;
    for vertex in fabric.vertices() {
        let band = (vertex.uv.y - 0.5).abs();
        let color = if band > 0.46 {
            0xaf1432
        } else if (band - 0.36).abs() < 0.032 {
            GOLD
        } else if vertex.uv.y < 0.16 {
            0xff6871
        } else {
            RED
        };
        let along = vertex.uv.x * 3.;
        let link = (along as u16).min(2);
        let w = along - f32::from(link);
        model.positions.push(vertex.position);
        model.normals.push(vertex.normal);
        model.colors.push(tint(color));
        model.skin.push(VertexSkin {
            joints: [12 + link, 13 + link, 0, 0],
            weights: [1. - w, w, 0., 0.],
        });
    }
    model
        .indices
        .extend(fabric.indices().iter().map(|i| base + i));
    Ok(())
}
