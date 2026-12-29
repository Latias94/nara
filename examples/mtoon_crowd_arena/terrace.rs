//! The fan-shaped stands rise one riser for every two ranks.
use super::*;
use art::{BLUE, GOLD, JADE, Model, NIGHT, RED, WHITE};
use nara::texture_gen::Canvas2d;

pub fn sky(night: bool) -> DemoResult<StandardMaterial> {
    let mut canvas = Canvas2d::new(2520, 1620)?;
    let (horizon, zenith, sun) = if night {
        (
            v(0.83, 0.135, 0.26),
            v(0.023, 0.012, 0.117),
            v(0.84, 0.96, 1.),
        )
    } else {
        (v(1., 0.83, 0.52), v(0.055, 0.38, 0.95), v(1., 0.97, 0.67))
    };
    canvas.fill_fn(|x, y| {
        let p = Vec2::new(x as f32 / 3. - 420., 158. - y as f32 / 3.);
        let d = p - Vec2::new(-34., 36.);
        let r = d.length();
        let a = d.y.atan2(d.x);
        let mut c = horizon.lerp(zenith, (p.y / 64.).clamp(0., 1.).sqrt());
        c = c.lerp(sun, 0.4 * (-0.045 * r).exp());
        if r < 13.
            || (r - 16.).abs() < 0.25
            || (r - 20.).abs() < 0.12
            || ((r - 18.).abs() < 1.1 && (a * 48.).cos() > 0.91)
        {
            c = sun;
        }
        for k in 0..3 {
            let u = p.x * 0.1 + k as f32 * 13.;
            let base = 8. + k as f32 * 14.;
            let h = base + 2. * (u * 0.42).sin() + 1.3 * (u * 2.5).cos() + 3. * u.cos();
            if p.y > base - 3. && p.y < h && r > 17. {
                c = c.lerp(sun, if night { 0.12 } else { 0.69 });
            }
        }
        if p.y < 0. {
            c = c.lerp(zenith, (-p.y / 175.).min(1.));
        }
        Color::rgb(c.x, c.y, c.z)
    });
    Ok(
        StandardMaterial::unlit(Color::WHITE).base_color_texture(TextureRef::inline(
            canvas.into_image_asset(ImageColorSpace::Srgb)?,
        )),
    )
}

pub fn build() -> DemoResult<Arc<MeshAsset>> {
    let mut m = Model::default();
    let cube = geo::cuboid(Vec3::ONE)?;
    let drum = geo::cylinder(1., 1., 80)?;
    let gem = geo::cone(1., 1., 4)?;
    let ring = geo::torus(1., 0.014, 96, 6)?;
    let flat = Quat::IDENTITY;
    let tilt = Quat::from_rotation_z;
    for (y, r, h, c) in [
        (-0.56, 3.8, 0.91, BLUE),
        (-0.12, 3.62, 0.15, GOLD),
        (-0.053, 3.56, 0.105, WHITE),
    ] {
        m.add(&drum, 0, c, v(0., y, 0.), v(r, h, r), flat);
    }
    for (r, c) in [(1.62, GOLD), (2.64, BLUE), (2.82, GOLD), (3.47, GOLD)] {
        m.add(&ring, 0, c, Vec3::ZERO, v(r, 0.21, r), flat);
    }
    for i in 0..32 {
        let angle = TAU * i as f32 / 32.;
        let q = Quat::from_rotation_y(angle);
        let length = if i % 4 == 0 { 1.29 } else { 0.43 };
        m.add(
            &cube,
            0,
            if i % 4 == 0 { BLUE } else { GOLD },
            q * v(0., 0., 2.53 - length * 0.5),
            v(0.076, 0.008, length),
            q,
        );
    }
    // The left boot lands one step above the right at both warp marks.
    for (y, h, c) in [(0.055, 0.11, GOLD), (0.125, 0.03, WHITE)] {
        m.add(&cube, 0, c, v(-0.85, y, 0.33), v(1.64, h, 1.43), flat);
    }
    for i in 0..50 {
        let y = -1.24 + 0.23 * i as f32;
        let z = -4.865 - i as f32 * 2.26;
        for (x, w, c) in [
            (0., 120., if i % 2 == 0 { WHITE } else { 0xc2d6f1 }),
            (0., 3.5, RED),
            (-1.89, 0.13, GOLD),
            (1.89, 0.13, GOLD),
        ] {
            m.add(
                &cube,
                0,
                c,
                v(x, y - if w > 5. { 0.15 } else { 0.123 }, z),
                v(w, 0.3, 2.26),
                flat,
            );
        }
        if i % 2 == 0 {
            m.add(
                &cube,
                0,
                GOLD,
                v(0., y + 0.044, z),
                v(0.58, 0.02, 0.58),
                Quat::from_rotation_y(TAU / 8.),
            );
        }
    }
    for s in [-1., 1.] {
        for i in 0..10 {
            let z = -6. - i as f32 * 11.3;
            let y = -1.24 + i as f32 * 1.15;
            for x in [s * (if i == 0 { 4.85 } else { 1.95 }), s * 24., s * 55.] {
                let p = v(x, y, z);
                let c = if i % 2 == 0 { RED } else { BLUE };
                for (dy, w, h, col) in [
                    (0.22, 0.66, 0.44, WHITE),
                    (0.5, 0.55, 0.14, GOLD),
                    (2.74, 0.088, 4.55, NIGHT),
                    (5., 0.15, 0.34, GOLD),
                ] {
                    m.add(&cube, 0, col, p + Vec3::Y * dy, v(w, h, w), flat);
                }
                m.add(&gem, 0, GOLD, p + Vec3::Y * 5.39, v(0.18, 0.5, 0.18), flat);
                let flag = p + v(s * 0.58, 3.46, 0.);
                m.add(&cube, 0, c, flag, v(0.97, 2.65, 0.06), flat);
                for (dy, w, h) in [(1.37, 1.48, 0.067), (-1.16, 1., 0.052), (1.13, 1., 0.031)] {
                    m.add(&cube, 0, GOLD, flag + Vec3::Y * dy, v(w, h, 0.084), flat);
                }
                for (w, col) in [(0.47, GOLD), (0.31, c), (0.16, WHITE)] {
                    m.add(
                        &cube,
                        0,
                        col,
                        flag + v(0., 0.16, 0.084 - w * 0.07),
                        v(w, w, 0.025),
                        tilt(TAU / 8.),
                    );
                }
            }
        }
    }
    for (x, y, z, scale) in [
        (0., 0.15, -28., 0.78),
        (-32., 5., -61., 1.5),
        (32., 5., -61., 1.5),
        (0., 11., -112., 1.91),
    ] {
        let p = v(x, y, z);
        for s in [-1., 1.] {
            for (dy, w, h, c) in [
                (3., 0.57, 6., RED),
                (0.67, 0.81, 1.43, NIGHT),
                (1.45, 0.82, 0.18, GOLD),
                (5.8, 0.82, 0.21, GOLD),
            ] {
                m.add(
                    &cube,
                    0,
                    c,
                    p + v(s * 3.94, dy, 0.) * scale,
                    v(w, h, w) * scale,
                    tilt(s * 0.056),
                );
            }
            for (dy, c) in [(6.64, NIGHT), (6.94, GOLD)] {
                m.add(
                    &cube,
                    0,
                    c,
                    p + v(s * 5.45, dy, 0.) * scale,
                    v(2.48, 0.32, 1.) * scale,
                    tilt(s * 0.24),
                );
            }
        }
        for (dy, w, h, col) in [
            (4.76, 10.8, 0.32, RED),
            (5.44, 1.02, 1.55, GOLD),
            (6., 11., 0.54, RED),
            (6.38, 9., 0.39, NIGHT),
            (6.64, 9., 0.19, GOLD),
        ] {
            m.add(
                &cube,
                0,
                col,
                p + Vec3::Y * dy * scale,
                v(w, h, 0.99) * scale,
                flat,
            );
        }
        m.add(
            &ring,
            0,
            GOLD,
            p + v(0., 4.1, -1.3) * scale,
            Vec3::splat(4.4 * scale),
            Quat::from_rotation_x(TAU / 4.),
        );
    }
    for i in 0..420 {
        let a = i as f32 * 2.39996;
        let d = 4. + (i % 41) as f32;
        let p = v(d * a.cos(), 0.25 + (a * 0.17).sin().abs() * d * 0.46, -d);
        m.add(
            &cube,
            0,
            [GOLD, RED, JADE, WHITE][i % 4],
            p,
            v(0.069, 0.125, 0.016),
            tilt(a),
        );
    }
    m.finish(false)
}
