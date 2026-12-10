fn nara_surface_reflection_basis(normal: vec3f) -> mat2x3f {
    let axis = select(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 1.0, 0.0), abs(normal.z) > 0.9);
    let tangent = normalize(cross(axis, normal));
    return mat2x3f(tangent, cross(normal, tangent));
}
