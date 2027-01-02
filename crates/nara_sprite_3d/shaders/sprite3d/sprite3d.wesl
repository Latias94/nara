import package::pbr::view_lighting::{DirectionalCascades, directional_visibility, hemisphere_radiance, shadow_rotation, cloud_shadow_visibility};
import package::pbr::fog_profile::{ViewFog, apply_fog_with};
import package::core::math::unit;

struct SpriteView {
    raster: mat4x4f,
    current: mat4x4f,
    previous: mat4x4f,
    normal_view: mat4x4f,
    previous_depth: vec4f,
    eye: vec4f,
    forward: vec4f,
    sun: vec4f,
    intensity: vec4f,
    ambient: vec4f,
    horizon: vec4f,
    zenith: vec4f,
    fog: ViewFog,
    csm: DirectionalCascades,
    caster: vec4f,
    caster_intensity: vec4f,
    cloud_bounds: vec4f,
    cloud_light: vec4f,
}
struct Instance {
    anchor: vec4f,
    center: vec4f,
    right: vec4f,
    up: vec4f,
    old_center: vec4f,
    old_right: vec4f,
    old_up: vec4f,
    region: vec4f,
    logical_size_flip: vec4f, // logical sheet size in xy, UV and tangent signs in zw
    tint: vec4f,
    outline: vec4f,
    rim: vec4f,
    surface: vec4f, // alpha threshold, outline width, flash, reactive
    lighting: vec4f, // bend, wrap, receive shadows, normal map
    flags: vec4f, // sharp, double sided, history valid, upright light-facing shadow
    silhouette: vec4f, // linear color and strength
    gap_width: vec4f, // view depth gap, width in texels and relative quad padding
}
@group(0) @binding(0) var<uniform> camera: SpriteView;
@group(0) @binding(1) var<storage, read> sprites: array<Instance>;
@group(1) @binding(0) var albedo: texture_2d<f32>;
@group(1) @binding(1) var normals: texture_2d<f32>;
@group(1) @binding(2) var linear_clamp: sampler;
@group(2) @binding(0) var cascades: texture_depth_2d_array;
@group(2) @binding(1) var comparison: sampler_comparison;
@group(2) @binding(2) var indirect: texture_2d<f32>;
@group(2) @binding(3) var contact: texture_storage_2d<r32float, read>;
@group(2) @binding(4) var clouds: texture_2d<f32>;

struct Vertex {
    @builtin(position) position: vec4f,
    @if(PER_SAMPLE) @location(0) @interpolate(perspective, sample) uv: vec2f,
    @else @location(0) uv: vec2f,
    @if(PER_SAMPLE) @location(1) @interpolate(perspective, sample) relative: vec3f,
    @else @location(1) relative: vec3f,
    @if(PER_SAMPLE) @location(2) @interpolate(perspective, sample) current: vec4f,
    @else @location(2) current: vec4f,
    @if(PER_SAMPLE) @location(3) @interpolate(perspective, sample) previous: vec4f,
    @else @location(3) previous: vec4f,
    @location(4) @interpolate(flat) index: u32,
}
fn sprite_vertex(vertex: u32, index: u32, scale: vec2f) -> Vertex {
    let p = array<vec2f,6>(vec2f(-1,-1),vec2f(1,-1),vec2f(1,1),vec2f(-1,-1),vec2f(1,1),vec2f(-1,1))[vertex] * scale;
    let s = sprites[index];
    let pos = s.center.xyz + s.right.xyz * p.x + s.up.xyz * p.y;
    let old = s.old_center.xyz + s.old_right.xyz * p.x + s.old_up.xyz * p.y;
    let uv = p * vec2f(0.5,-0.5) * s.logical_size_flip.zw + 0.5;
    return Vertex(camera.raster * vec4f(pos,1), mix(s.region.xy,s.region.zw,uv), pos,
        camera.current * vec4f(pos,1), camera.previous * vec4f(old,1), index);
}
@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> Vertex {
    return sprite_vertex(vertex,index,vec2f(1));
}
@vertex fn vs_silhouette(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> Vertex {
    let params = sprites[index].gap_width;
    var v = sprite_vertex(vertex,index,1.0 + params.zw);
    let gap = params.x;
    // Move only the tested depth towards the eye. Preserve XY/W and the UV footprint
    // even under perspective, and clip gaps that would cross the near plane.
    if gap > 0.0 && v.position.w > 0.0 {
        let closer = v.position - camera.raster * vec4f(camera.forward.xyz * gap,0);
        if closer.w > 0.0 {
            v.position.z = (closer.z / closer.w) * v.position.w;
        } else {
            v.position.z = 2.0 * v.position.w;
        }
    }
    return v;
}
fn atlas_uv(uv: vec2f, s: Instance) -> vec2f {
    let half_texel = 0.5 / vec2f(textureDimensions(albedo));
    let lo = s.region.xy + half_texel;
    let hi = s.region.zw - half_texel;
    return select(0.5*(s.region.xy+s.region.zw),clamp(uv,lo,max(lo,hi)),lo <= hi);
}

fn filtered_uv(v: Vertex, s: Instance) -> vec2f {
    let extent = vec2f(textureDimensions(albedo));
    // Shift the origin to texel centers. The transition spans one screen pixel.
    let texel = v.uv * extent + 0.5;
    let fw = max(fwidth(texel),vec2f(0.0001));
    let blend = clamp((fract(texel)-0.5)/fw+0.5,vec2f(0),vec2f(1));
    return select(v.uv, (floor(texel)+blend-0.5)/extent, s.flags.x > 0.0);
}
fn pixel_uv(v: Vertex, s: Instance) -> vec2f {
    return atlas_uv(filtered_uv(v,s),s);
}
fn neighbor(uv: vec2f, s: Instance) -> f32 {
    if any(uv < s.region.xy) || any(uv >= s.region.zw) { return 0.0; }
    return textureSampleLevel(albedo,linear_clamp,atlas_uv(uv,s),0.0).a;
}
fn ring_alpha(uv: vec2f, s: Instance, d: vec2f) -> f32 {
    let x = vec2f(d.x,0.0);
    let y = vec2f(0.0,d.y);
    let axial = max(max(neighbor(uv+x,s),neighbor(uv-x,s)),max(neighbor(uv+y,s),neighbor(uv-y,s)));
    let diagonal = max(max(neighbor(uv+x+y,s),neighbor(uv-x-y,s)),max(neighbor(uv+x-y,s),neighbor(uv-x+y,s)));
    return max(axial,diagonal);
}
// An overflowing HDR product followed by a zero weight can also produce NaN.
fn hdr(value: vec4f) -> vec4f {
    let nan = (bitcast<vec4u>(value) & vec4u(0x7fffffffu)) > vec4u(0x7f800000u);
    return select(clamp(value,vec4f(0.0),vec4f(65504.0)),vec4f(0.0),nan);
}
fn silhouette_color(v: Vertex, front: bool) -> vec4f {
    let s = sprites[v.index];
    // Test logical bounds before clamping, including on the padded outer rim.
    let uv = filtered_uv(v,s);
    if (!front && s.flags.y == 0.0) || neighbor(uv,s) >= s.surface.x { discard; }
    let d = s.gap_width.y / s.logical_size_flip.xy;
    if ring_alpha(uv,s,d) >= s.surface.x { return hdr(s.silhouette); }
    let glow = ring_alpha(v.uv,s,d*1.5);
    if glow == 0.0 || s.surface.x > 1.0 { discard; }
    return hdr(vec4f(s.silhouette.rgb,s.silhouette.a*0.22*glow));
}
@fragment fn fs_occluded_silhouette(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return silhouette_color(v, front);
}
@fragment fn fs_silhouette_reactive(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return saturate(silhouette_color(v, front).a);
}
// All solid passes share the same coverage decision.
fn coverage(uv: vec2f, s: Instance, front: bool) -> vec4f {
    if !front && s.flags.y == 0.0 { discard; }
    let base = textureSampleLevel(albedo,linear_clamp,uv,0.0);
    if base.a >= s.surface.x { return vec4f(base.rgb*s.tint.rgb,0.0); }
    if s.outline.a > 0.0 && s.surface.y > 0.0 {
        let d = s.surface.y / s.logical_size_flip.xy;
        let x = vec2f(d.x,0.0);
        let y = vec2f(0.0,d.y);
        if max(max(neighbor(uv+x,s),neighbor(uv-x,s)),max(neighbor(uv+y,s),neighbor(uv-y,s))) >= s.surface.x {
            return vec4f(s.outline.rgb*s.outline.a,1.0);
        }
    }
    discard;
}
// Missing visibility means unoccluded. Invalid radiance contributes no light.
fn visibility_sample(value: f32) -> f32 {
    let invalid = (bitcast<u32>(value) & 0x7f800000u) == 0x7f800000u;
    return select(saturate(value), 1.0, invalid);
}
fn shading_normal(s: Instance, uv: vec2f, front: bool) -> vec3f {
    let t = unit(s.right.xyz,vec3f(1,0,0));
    let b = unit(s.up.xyz,vec3f(0,1,0));
    let n = unit(cross(t,b),vec3f(0,0,1))*select(-1.0,1.0,front);
    var result = n;
    if s.lighting.w > 0.0 {
        let local = textureSampleLevel(normals,linear_clamp,uv,0.0).xyz*2.0-1.0;
        result = unit(mat3x3f(t,b,n)*(local*vec3f(s.logical_size_flip.zw,1.0)),n);
    }
    return unit(mix(result,vec3f(0,1,0),s.lighting.x),n);
}
fn direct(n: vec3f, light: vec3f, color: vec3f, s: Instance) -> vec3f {
    let wrap = s.lighting.y;
    let cosine = dot(n,light);
    return color * max((cosine+wrap)/(1.0+wrap),0.0) + s.rim.rgb*s.rim.w*max(-cosine,0.0);
}
@fragment fn fs_main(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    // A light-facing caster crosses the visible billboard. Move receivers behind
    // that plane along their light ray so the card cannot shadow its own back half.
    let L = camera.caster.xyz;
    let horizontal = dot(L.xz,L.xz);
    let to_plane = dot(s.anchor.xz-v.relative.xz,L.xz)/max(horizontal,0.00001);
    let shift = select(0.0, max(to_plane,0.0), s.flags.w>0.0 && horizontal>0.00001);
    let receiver = v.relative + shift*L;
    let dx = dpdx(receiver);
    let dy = dpdy(receiver);
    let uv = pixel_uv(v,s);
    let base = coverage(uv,s,front);
    let n = shading_normal(s,uv,front);
    let pixel = vec2i(v.position.xy);
    let sample_fill = textureLoad(indirect,min(pixel,vec2i(textureDimensions(indirect))-1),0);
    let invalid = (bitcast<vec3u>(sample_fill.rgb) & vec3u(0x7f800000u)) == vec3u(0x7f800000u);
    let indirect_rgb = select(clamp(sample_fill.rgb,vec3f(0),vec3f(65504)),vec3f(0),invalid);
    let fill = vec4f(indirect_rgb, visibility_sample(sample_fill.a));
    let sky = hemisphere_radiance(camera.horizon.rgb,camera.zenith.rgb,n);
    var lit = base.rgb*((camera.ambient.rgb+0.25*sky)*fill.a+fill.rgb);
    var visibility = 1.0;
    var cloud = 1.0;
    if s.lighting.z > 0.0 {
        cloud = cloud_shadow_visibility(clouds,linear_clamp,camera.cloud_bounds,v.relative.xz);
        if camera.caster.w > 0.0 {
            let face = unit(cross(unit(s.right.xyz,vec3f(1,0,0)),unit(s.up.xyz,vec3f(0,1,0))),vec3f(0,0,1));
            let geometric = face*select(-1.0,1.0,dot(face,L)>=0.0);
            visibility = directional_visibility(cascades,comparison,camera.csm,receiver,geometric,camera.caster.xyz,
                shadow_rotation(v.position.xy),dx,dy,16u);
            visibility *= visibility_sample(textureLoad(contact,min(pixel,vec2i(textureDimensions(contact))-1)).r);
        }
    }
    let sun_cloud = select(1.0,cloud,dot(camera.cloud_light.xyz,camera.sun.xyz)>0.999);
    lit += direct(n,camera.sun.xyz,base.rgb,s)*camera.intensity.rgb*sun_cloud*select(1.0,visibility,camera.caster.w==2.0);
    if camera.caster.w == 1.0 {
        let caster_cloud = select(1.0,cloud,dot(camera.cloud_light.xyz,camera.caster.xyz)>0.999);
        lit += direct(n,camera.caster.xyz,base.rgb,s)*camera.caster_intensity.rgb*visibility*caster_cloud;
    }
    let shaded = mix(select(lit,base.rgb,base.a>0.0),vec3f(1.0),s.surface.z);
    return hdr(vec4f(apply_fog_with(shaded,v.relative,camera.fog,camera.eye,camera.forward.xyz),1.0));
}
@fragment fn fs_depth(v: Vertex, @builtin(front_facing) front: bool) {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
}
@fragment fn fs_shadow(v: Vertex) {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,true);
}
@fragment fn fs_normals(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    let uv = pixel_uv(v,s);
    _ = coverage(uv,s,front);
    let n = (camera.normal_view*vec4f(shading_normal(s,uv,front),0.0)).xyz;
    return vec4f(unit(n,vec3f(0,0,1))*select(-1.0,1.0,n.z>=0.0),1.0);
}
@fragment fn fs_velocity(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
    // Reverse-Z near plane is z = w, even when an orthographic near distance is negative.
    let depth = v.previous.w - v.previous.z;
    if s.flags.z == 0.0 || v.previous.w <= 0.0 || v.current.w <= 0.0 ||
        depth < 0.0 || (bitcast<u32>(depth) & 0x7f800000u) == 0x7f800000u {
        return vec4f(0.0);
    }
    let delta = (v.current.xy/v.current.w - v.previous.xy/v.previous.w)*vec2f(0.5,-0.5);
    if any((bitcast<vec2u>(delta) & vec2u(0x7f800000u)) == vec2u(0x7f800000u)) { return vec4f(0.0); }
    let z = dot(camera.previous_depth, v.previous);
    // A negative near plane can admit points behind the eye. Keep their
    // displacement for motion-only consumers, but reject depth-based history.
    if !(z > 0.0) { return vec4f(delta, 0.0, 0.0); }
    return vec4f(clamp(delta,vec2f(-65504.0),vec2f(65504.0)), log2(z), 1.0);
}
@fragment fn fs_reactive(v: Vertex, @builtin(front_facing) front: bool) -> @location(0) f32 {
    let s = sprites[v.index];
    _ = coverage(pixel_uv(v,s),s,front);
    return s.surface.w;
}
