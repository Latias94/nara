struct Params {
    crop: vec4u,
    mode: vec4u,
    transfer: vec4u,
};
@group(0) @binding(0) var plane0: texture_2d<f32>;
@group(0) @binding(1) var plane1: texture_2d<f32>;
@group(0) @binding(2) var plane2: texture_2d<f32>;
@group(0) @binding(3) var<uniform> params: Params;

@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let p = array<vec2f,3>(vec2f(-1,-1),vec2f(3,-1),vec2f(-1,3));
    return vec4f(p[i], 0, 1);
}

fn linearize(c: vec3f) -> vec3f {
    if params.transfer.x == 1u {
        return select(c/12.92, pow((c+0.055)/1.055,vec3f(2.4)), c>vec3f(0.04045));
    }
    return select(c/4.5, pow((c+0.099)/1.099,vec3f(1.0/0.45)), c>=vec3f(0.081));
}

@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let q = vec2u(pos.xy);
    let hi = params.crop.zw - vec2u(1u);
    var p = q;
    switch params.mode.y {
        case 90u: { p=vec2u(q.y,hi.y-q.x); }
        case 180u: { p=hi-q; }
        case 270u: { p=vec2u(hi.x-q.y,q.x); }
        default: {}
    }
    p += params.crop.xy;
    let c = textureLoad(plane0,p,0);
    if params.mode.x == 0u { return vec4f(linearize(c.rgb)*c.a,c.a); }
    let uv = textureLoad(plane1,p/2u,0);
    let cr = select(textureLoad(plane2,p/2u,0).r,uv.g,params.mode.x==2u);
    let limited = params.mode.z == 1u;
    let y = (c.r*255.0-select(0.0,16.0,limited))/select(255.0,219.0,limited);
    let cbcr = (vec2f(uv.r,cr)*255.0-128.0)/select(255.0,224.0,limited);
    let a = select(vec4f(1.402,0.344136,0.714136,1.772),vec4f(1.5748,0.187324,0.468124,1.8556),params.mode.w==1u);
    let rgb = vec3f(y+a.x*cbcr.y,y-dot(a.yz,cbcr),y+a.w*cbcr.x);
    return vec4f(linearize(clamp(rgb,vec3f(0),vec3f(1))),1);
}
