import nara::pbr::brdf::fresnel;
import super::plasma_palette::plasma_ramp;

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplaceOutput {
    let p = input.local_position;
    // The spinning shell supplies one phase to every camera and shadow draw.
    let rows = draws[input.instance_index].world_from_local_rows;
    let axis = vec2f(rows[0].x, rows[2].x);
    let phase = atan2(-axis.y, axis.x);
    let pulse = 0.026 * sin(phase) + 0.056 * sin(10.0 * p.y + 3.0 * p.x - phase)
        + 0.028 * sin(7.0 * p.z - 5.0 * p.x + 2.0 * phase);
    return VertexDisplaceOutput(input.world_position + input.world_normal * pulse,
        input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let phase = input.world_position.y * material_parameters.scan_density;
    let seam = input.uv0.x * 6.2831853;
    let microridges = pow(0.5 + 0.5 * sin(phase * 3.0 + seam * 4.0), 8.0);
    let roughness = mix(0.19, 0.52, 0.5 + 0.5 * sin(phase + seam));
    let metallic = mix(0.88, 0.28, microridges);
    let emissive = input.emissive + vec3f(0.88, 0.23, 0.07) * microridges * 0.55;
    return SurfaceOverrideOutput(input.base_color, input.world_normal, metallic, roughness,
        input.ao, emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let meridian = input.uv0.x * 6.2831853;
    let phase = input.world_position.y * material_parameters.scan_density + meridian;
    let twist = 1.35 * sin(meridian * 3.0);
    let band = pow(0.5 + 0.5 * sin(phase + twist), 4.0);
    let filaments = pow(0.5 + 0.5 * sin(3.0 * phase - 2.0 * twist), 10.0);
    let grazing = fresnel(vec3f(0.035), max(0.0, dot(input.world_normal, input.view_direction))).x;
    let plasma = plasma_ramp(band + 0.22 * filaments, material_parameters.pulse_color);
    return input.shaded_color * 0.8 + plasma * (0.19 + 0.92 * band + 0.31 * filaments)
        + vec3f(0.30, 1.40, 1.92) * grazing * 0.58;
}
