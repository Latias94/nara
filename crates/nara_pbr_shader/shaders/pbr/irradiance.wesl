// Real spherical harmonics through band four. Lambertian convolution cancels band three.
const IRRADIANCE_TERMS: u32 = 18u;

fn irradiance_basis(d: vec3f) -> array<f32, IRRADIANCE_TERMS> {
    let x = d.x;
    let y = d.y;
    let z = d.z;
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    return array(
        0.282094792,
        0.488602512 * y,
        0.488602512 * z,
        0.488602512 * x,
        1.092548431 * x * y,
        1.092548431 * y * z,
        0.315391565 * (3.0 * zz - 1.0),
        1.092548431 * x * z,
        0.546274215 * (xx - yy),
        2.503342942 * x * y * (xx - yy),
        1.770130770 * y * z * (3.0 * xx - yy),
        0.946174696 * x * y * (7.0 * zz - 1.0),
        0.669046544 * y * z * (7.0 * zz - 3.0),
        0.105785547 * ((35.0 * zz - 30.0) * zz + 3.0),
        0.669046544 * x * z * (7.0 * zz - 3.0),
        0.473087348 * (xx - yy) * (7.0 * zz - 1.0),
        1.770130770 * x * z * (xx - 3.0 * yy),
        0.625835735 * (xx * xx - 6.0 * xx * yy + yy * yy),
    );
}

// Band weights of the clamped cosine kernel divided by PI, including the solid-angle integral.
fn irradiance_band_weight(index: u32) -> f32 {
    if index == 0u { return 1.0; }
    if index < 4u { return 2.0 / 3.0; }
    if index < 9u { return 1.0 / 4.0; }
    return -1.0 / 24.0;
}
