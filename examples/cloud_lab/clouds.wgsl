// Distances are measured in studio units. The sun vector points toward the light.
struct Frame {
    eye: vec4f,       // time
    forward: vec4f,   // tangent of vertical half-angle
    right: vec4f,     // extinction
    up: vec4f,        // lobe count
    sun: vec4f,       // family
    mode: vec4f,      // diagnostic, split, section, light rig
    sample: vec4f,    // sequence, new sample weight, seed offset
    zenith: vec4f, horizon: vec4f, key: vec4f,
    sky: vec4f, bounce: vec4f, shadow: vec4f,
}
struct Lobe { center: vec4f, radii: vec4f }
@group(0) @binding(0) var<uniform> frame: Frame;
@group(0) @binding(1) var linear: sampler;
@group(0) @binding(2) var periodic: sampler;
@group(0) @binding(3) var<storage, read> lobes: array<Lobe>;
@group(0) @binding(4) var cells: texture_3d<f32>;
@group(0) @binding(5) var scaffold: texture_3d<f32>;
@group(0) @binding(6) var field: texture_3d<f32>;
@group(0) @binding(7) var visibility: texture_3d<f32>;
@group(0) @binding(8) var indirect: texture_3d<f32>;
@group(0) @binding(9) var volume: texture_storage_3d<rgba8unorm, write>;
@group(0) @binding(10) var history: texture_2d<f32>;
@group(0) @binding(11) var film: texture_storage_2d<rgba16float, write>;

const span = vec3f(10,7,10);
fn position(id: vec3u) -> vec3f {
    return ((vec3f(id)+0.5)/vec3f(textureDimensions(volume))-0.5)*span;
}
fn uvw(p: vec3f) -> vec3f { return p/span+0.5; }
fn family() -> u32 { return u32(frame.sun.w); }
fn deck() -> bool { return family()==5u || family()==7u; }
fn address(p: vec3f) -> vec3f {
    let uv = uvw(p);
    if !deck() { return uv; }
    let tile = 1.0-abs(2.0*fract(uv.xz*0.5)-1.0);
    return vec3f(tile.x,uv.y,tile.y);
}

// Wrap the lattice, including the neighbours across the seam. Gradient and
// feature-point noise use different slices of the integer hash.
fn hash(p: vec3u) -> vec3f {
    var h = p*vec3u(1597334677u,3812015801u,2798796415u);
    h = (h ^ h.yzx ^ h.zxy)*vec3u(2246822519u,3266489917u,668265263u);
    h = (h ^ (h >> vec3u(16)))*vec3u(3266489917u);
    return vec3f(h >> vec3u(8))/16777216.0;
}
fn lattice(p: vec3i, n: i32) -> vec3f { return hash(vec3u((p+vec3i(n))%vec3i(n))); }
fn perlin(p: vec3f,n: i32) -> f32 {
    let q = p*f32(n);
    let t = fract(q);
    let fade = t*t*t*(t*(t*6.0-15.0)+10.0);
    var value = 0.0;
    for(var i=0u;i<8u;i++) {
        let corner = vec3u(i,i>>1u,i>>2u)&vec3u(1);
        let w = mix(1.0-fade,fade,vec3f(corner));
        let grad = normalize(lattice(vec3i(floor(q))+vec3i(corner),n)-0.49999);
        value += w.x*w.y*w.z*dot(grad,t-vec3f(corner));
    }
    return value;
}
fn worley(p: vec3f,n: i32) -> f32 {
    let q = p*f32(n);
    var nearest = 2.0;
    for(var i=0;i<27;i++) {
        let delta = vec3i(i%3,(i/3)%3,i/9)-vec3i(1);
        let center = lattice(vec3i(floor(q))+delta,n);
        let offset = vec3f(delta)+center-fract(q);
        nearest = min(nearest,dot(offset,offset));
    }
    return saturate(1.1-1.17*sqrt(nearest));
}
@compute @workgroup_size(4, 4, 4)
fn noise_main(@builtin(global_invocation_id) id: vec3u) {
    let p = (vec3f(id)+0.5)/64.0;
    let a = worley(p,4);
    let b = worley(p,8);
    let c = worley(p,16);
    let d = worley(p,32);
    let grad = perlin(p,4)+0.45*perlin(p,8);
    let curl = perlin(p+vec3f(0,0.016,0),8)-perlin(p-vec3f(0,0.016,0),8);
    textureStore(volume,id,vec4f(0.5+grad*0.96+(a-0.5)*0.53,
        0.65*a+0.25*b+0.1*c,0.64*b+0.26*c+0.1*d,0.32+curl+0.36*c));
}

// Inside is positive. Scaling by the shortest radius bounds the gradient,
// which also makes the field useful for conservative sphere tracing.
@compute @workgroup_size(4, 4, 4)
fn form_main(@builtin(global_invocation_id) id: vec3u) {
    let p = position(id);
    var sdf = -1.0;
    for(var i=0u;i<u32(frame.up.w);i++) {
        let l = lobes[i];
        let dist = (1.0-length((p-l.center.xyz)/l.radii.xyz))*l.radii.w;
        let width = l.center.w;
        let overlap = max(width-abs(dist-sdf),0.0);
        sdf = max(sdf,dist)+0.25*overlap*overlap/width;
    }
    textureStore(volume,id,vec4f(saturate(0.5+sdf*0.5),0,0,1));
}
fn distance_at(p: vec3f) -> f32 {
    return 2.0*textureSampleLevel(scaffold,linear,address(p),0).r-1.0;
}
fn noise(p: vec3f) -> vec4f {
    return textureSampleLevel(cells,periodic,p+frame.sample.zwz,0)-0.5;
}
fn grit(n: vec4f) -> f32 { return dot(n,vec4f(0.27,0.46,0.2,0.07)); }
fn texture_gain() -> f32 {
    switch family() {
        case 2u: {return 0.55;}
        case 3u: {return 0.085;}
        case 4u: {return 0.29;}
        case 6u: {return 0.73;}
        default: {return 1.0;}
    }
}
@compute @workgroup_size(4, 4, 4)
fn erode_main(@builtin(global_invocation_id) id: vec3u) {
    let p = position(id);
    let h = uvw(p).y;
    let t = frame.eye.w;
    let gain = texture_gain();
    let spin = select(0.09,0.58,family()==6u)*sin(0.063*t+0.3*p.y);
    let axis = mat2x2f(cos(spin),sin(spin),-sin(spin),cos(spin))*p.xz;
    let shear = (h*h+0.06)*sin(t*0.071);
    let wind = vec3f(-0.024,-0.013,0.006)*t;
    var q = vec3f(axis.x-shear,p.y-0.12*h*sin(t*0.3+p.z),axis.y);
    var scale = vec3f(1);
    if family()==2u {
        q.y += 0.067*q.x*q.x+0.19*sin(q.x+q.z);
        scale = vec3f(0.21,2.9,1.3);
    } else if family()==3u {
        q.y += 0.037*dot(q.xz,q.xz);
        scale = vec3f(0.4,1,0.4);
    } else if family()==1u && q.y>1.3 {
        scale = mix(scale,vec3f(0.23,2.2,1),smoothstep(1.3,2.0,q.y));
    }
    let x = (q+wind)*scale;
    let large = noise(x*0.119);
    let mid = noise(x*0.278+0.092*large.agr);
    let small = noise(x*0.656+0.065*mid.rab);
    let billow = noise(x*1.23+0.046*small.arg);
    q += gain*(0.44*large.rga+0.3*mid.abr+0.107*small.gba);
    var base = distance_at(q);
    if family()==7u {
        base = max(base,min(-0.23-q.y+0.35*large.r,q.y+1.7));
    } else if family()==6u {
        let polar = q.xz+vec2f(0.36-0.23*q.y,0);
        let angle = atan2(polar.y,polar.x+0.00001);
        let band = cos(q.y*6.9+angle*2.0+0.48*sin(angle*3.0));
        let radius = 2.24+0.76*q.y+0.39*band+0.23*large.r;
        base = max(base-0.12,min(radius-length(polar),1.72-abs(q.y)));
    }
    var d = base+gain*(0.32*large.r+0.59*grit(mid)+0.50*grit(small)+0.31*grit(billow)-0.078);
    if family()==0u {
        // Dry entrainment at the join between rising columns.
        let gap = q.xy-vec2f(0.66+0.32*sin(q.z*2.3),0.06+0.26*q.x)+mid.rb*0.52;
        d = min(d,length(gap)-0.41+0.3*small.g);
        d = min(d,p.y+1.94+0.14*mid.r+0.09*small.g);
    }
    let wall = span*0.5-abs(p);
    d = min(d,select(min(min(wall.x,wall.z),wall.y),wall.y,deck())-0.125);
    let density = smoothstep(-0.096,0.219,d);
    let detail = 1.0-smoothstep(0.03,0.22,abs(d));
    textureStore(volume,id,vec4f(density,h,detail,smoothstep(-0.17,0.27,base)));
}

fn mass(p: vec3f) -> f32 {
    let wall = abs(p)-span*0.5;
    if wall.y>0.0 || (!deck() && max(wall.x,wall.z)>0.0) { return 0.0; }
    return textureSampleLevel(field,linear,address(p),0).r;
}
fn cone(p: vec3f, side: f32) -> f32 {
    var sum = 0.0;
    for(var i=0;i<6;i++) {
        let angle = f32(i)*2.39996;
        let step = 0.11*exp2(0.72*f32(i));
        sum += mass(p+step*vec3f(cos(angle)*0.66,side,sin(angle)*0.66));
    }
    return exp(-0.68*sum);
}
@compute @workgroup_size(4, 4, 4)
fn light_main(@builtin(global_invocation_id) id: vec3u) {
    let p = position(id);
    var depth = 0.0;
    var t = 0.0;
    var step = 0.047;
    for(var j=0;j<20;j++) {
        depth += mass(p+frame.sun.xyz*(t+step*0.5))*step;
        t += step;
        step *= 1.24;
        if depth>2.8 { break; }
    }
    let tau = depth*frame.right.w;
    let lit = mass(p)*(0.54*exp(-0.32*tau)+0.46*exp(-0.068*tau));
    textureStore(volume,id,vec4f(exp(-tau),cone(p,1.0),cone(p,-1.0),lit));
}
@compute @workgroup_size(4, 4, 4)
fn bounce_main(@builtin(global_invocation_id) id: vec3u) {
    let p = position(id);
    var flux = vec3f(0);
    var total = 0.0;
    for(var i=0;i<125;i++) {
        let v = vec3f(vec3i(i%5,(i/5)%5,i/25)-vec3i(2));
        let weight = 1.0/(1.0+dot(v,v));
        let probe = textureSampleLevel(visibility,linear,address(p+v*0.253),0);
        let fill = frame.sky.rgb*probe.g+frame.bounce.rgb*probe.b;
        flux += weight*probe.a*(frame.key.rgb+fill*1.8);
        total += weight;
    }
    textureStore(volume,id,vec4f(flux/total,1));
}

// A finite window on a mirrored cloud deck hides the far boundary in mist.
fn intersect(origin: vec3f, ray: vec3f) -> vec2f {
    let radius = select(span*0.5,vec3f(38,3.5,38),deck());
    let clip = select(radius.z,0.0,frame.mode.z>0.5);
    let reciprocal = select(vec3f(-1),vec3f(1),ray>=vec3f(0))/max(abs(ray),vec3f(0.000001));
    let a = (-radius-origin)*reciprocal;
    let b = (vec3f(radius.xy,clip)-origin)*reciprocal;
    let lo = min(a,b);
    let hi = max(a,b);
    return vec2f(max(0.0,max(lo.x,max(lo.y,lo.z))),min(hi.x,min(hi.y,hi.z)));
}
struct SkySample {
    air: vec3f,
    background: vec3f,
}
fn atmosphere(ray: vec3f, mu: f32) -> SkySample {
    let elevation = ray.y+0.043;
    let falloff = exp(-7.6*sqrt(elevation*elevation+0.00052));
    let low = frame.shadow.rgb+frame.sky.rgb*0.31;
    let high = mix(low,frame.zenith.rgb,smoothstep(-0.062,0.08,elevation));
    var sky = mix(high,frame.horizon.rgb,falloff);
    let t = frame.eye.w;
    let thin = ray*vec3f(1.05,6.9,1.4)-vec3f(0.00073*t,0,0);
    let wisps = noise(thin*0.52);
    let veil = 0.67*wisps.r+0.36*noise(thin*1.86+wisps.arg*0.25).r;
    sky += smoothstep(0.06,0.37,veil)*(frame.sky.rgb+0.21*frame.key.rgb)*0.069;
    let moon = frame.mode.w==6.0;
    if moon && ray.y>0.0 {
        let stars = ray*215.0;
        let h = hash(vec3u(floor(stars+256.0)));
        let star = exp(-18.0*dot(fract(stars)-h,fract(stars)-h));
        sky += vec3f(star*smoothstep(0.98,1.0,h.x)*smoothstep(0.01,0.26,ray.y));
    }
    let a = max(0.0,1.0-mu);
    let wide_mie = 0.019*exp(-3.8*a)+0.131*exp(-21.0*a);
    let air = sky+frame.key.rgb*(wide_mie*frame.horizon.w);
    let tight_mie = 0.31*exp(-127.0*a)+1.65*exp(-1750.0*a);
    let disk = 1.0-smoothstep(0.000043,0.000058,a*select(1.0,0.35,moon));
    let background = air+frame.key.rgb*(tight_mie*frame.horizon.w+disk*16.0);
    return SkySample(air,background);
}
fn hg(mu: f32,g: f32) -> f32 {
    let den = 1.0+g*g-2.0*mu*g;
    return (1.0-g*g)/(den*sqrt(den));
}
fn phases(mu: f32) -> vec3f {
    var weights = vec3f(0);
    var g = 0.68;
    var power = 0.42;
    for(var j=0;j<3;j++) {
        weights[j] = power*(0.67*hg(mu,g)+0.33*hg(mu,-0.48*g));
        power *= 0.68;
        g *= 0.54;
    }
    weights.x += frame.horizon.w*0.071*hg(mu,0.87);
    return weights;
}
fn fine_density(p: vec3f, voxel: vec4f) -> f32 {
    if voxel.b<0.001 { return voxel.r; }
    let scroll = frame.eye.w*vec3f(-0.047,-0.026,0.012);
    let a = noise(2.38*p+scroll);
    let b = noise(5.42*p+0.068*a.bra+scroll*2.3);
    let c = noise(11.76*p+0.041*b.arg+scroll*4.0);
    let carve = texture_gain()*voxel.b*(1.24*grit(a)+0.75*grit(b)+0.41*grit(c)-0.085);
    return smoothstep(0.104,0.85,voxel.r+carve);
}
fn scatter(p: vec3f, voxel: vec4f, rho: f32, weights: vec3f, isolated: bool) -> vec3f {
    let sun = frame.sun.xyz;
    let aperture = textureSampleLevel(visibility,linear,address(p),0);
    let far = textureSampleLevel(visibility,linear,address(p+sun*0.164),0);
    let near_p = p+sun*0.057;
    let near = fine_density(near_p,textureSampleLevel(field,linear,address(near_p),0));
    let tau = frame.right.w*(0.025*rho+0.079*near+0.06*mass(p+sun*0.131));
    // The cache holds true transmission. Recover long paths below one UNORM
    // step using the illuminated fraction of occupied cells.
    let deep = -log(clamp(far.a*1.6,0.035,1.0))*12.0;
    let shadow = mix(deep,-log(max(0.001,far.r)),smoothstep(0.0,0.009,far.r));
    let orders = exp(-(tau+shadow)*vec3f(1,0.33,0.083))*weights;
    let powder = 0.51+0.49*(1.0-exp(-4.6*rho));
    let silver = frame.horizon.w*0.21*voxel.b*exp(-0.65*(shadow+tau));
    let bounce = textureSampleLevel(indirect,linear,address(p),0).rgb;
    let multiple = frame.key.rgb*(orders.y+orders.z+silver)*powder+bounce*0.56;
    if isolated { return multiple; }
    let skylight = frame.sky.rgb*((0.21+voxel.g*0.45)*aperture.g+voxel.g*0.084);
    let reflected = frame.bounce.rgb*aperture.b*(0.49-0.27*voxel.g);
    return frame.key.rgb*orders.x*powder+multiple+skylight+reflected+frame.shadow.rgb;
}

fn studio_bg(ray: vec3f) -> vec3f {
    return vec3f(0.011,0.023,0.049)*(1.12-0.79*ray.y);
}
fn scaffold_view(ray: vec3f, interval: vec2f, contours: bool) -> vec3f {
    var t = interval.x;
    for(var i=0;i<188;i++) {
        if t>=interval.y {break;}
        let p = frame.eye.xyz+t*ray;
        let d = distance_at(p);
        if d>=-0.002 {
            let e = vec2f(0.048,0);
            var n = normalize(vec3f(distance_at(p-e.xyy)-distance_at(p+e.xyy),
                distance_at(p-e.yxy)-distance_at(p+e.yxy),distance_at(p-e.yyx)-distance_at(p+e.yyx))+0.000001);
            if frame.mode.z>0.5 && abs(p.z)<0.002 { n=vec3f(0,0,1); }
            let soft = saturate(dot(n,normalize(vec3f(-0.47,0.75,0.54)))*0.65+0.4);
            let rim = pow(saturate(1.0+dot(n,ray)),3.0);
            let ao = saturate(0.43-1.65*distance_at(p+n*0.35));
            let lit = mix(vec3f(0.036,0.099,0.21),vec3f(0.86,1.24,1.44),soft*soft)*ao;
            if !contours { return lit+rim*vec3f(0.12,0.38,0.55); }
            // Probe a parallel section inside the surface. On the slice plane
            // display the actual distance at the cut, including the zero line.
            let section = select(distance_at(p+ray*0.38),d,abs(p.z)<0.002 && frame.mode.z>0.5);
            let lines = pow(0.5+0.5*cos(62.83*section),5.0);
            let ink = mix(vec3f(0.16,0.68,0.93),vec3f(1.0,0.41,0.08),smoothstep(0.0,0.72,section));
            return lit*0.33+ink*(0.13+lines*0.84)+rim*0.41;
        }
        t += max(0.004,-d*0.82);
    }
    return studio_bg(ray);
}

// Integrate light in the clear air between the observer and the first opaque
// surface. Rays outside the cache enter through its sun-facing intersection.
fn shafts(ray: vec3f,mu: f32,travel: f32,jitter: f32,color: vec3f) -> vec3f {
    let path = min(travel,17.0);
    var shade = 0.0;
    for(var i=0;i<21;i++) {
        let q = frame.eye.xyz+ray*path*(f32(i)+jitter)/21.0;
        let hit = intersect(q,frame.sun.xyz);
        if hit.x<hit.y {
            let probe = q+hit.x*frame.sun.xyz;
            let transmission = textureSampleLevel(visibility,linear,address(probe),0).r;
            shade += (1.0-transmission)*exp(-0.15*hit.x);
        }
    }
    let shadow = path*shade/21.0;
    let power = frame.key.w*(0.14+pow(max(mu,0.0),6.0));
    return color*exp(-0.088*shadow*power)+frame.key.rgb*power*0.0039*(path-shadow)*exp(-0.19*shadow);
}
// Advance from grid face to grid face so that even grazing rays visit thin cells.
fn voxels(ray: vec3f, interval: vec2f) -> vec3f {
    let dims = vec3f(textureDimensions(field));
    let rate = ray*dims/span;
    let stride = 1.0/max(abs(rate),vec3f(0.000001));
    var t = interval.x;
    var normal = vec3f(0,0,1);
    for(var i=0;i<512 && t<interval.y;i++) {
        let p = frame.eye.xyz+ray*(t+0.0001);
        let grid = address(p)*dims;
        let rho = textureLoad(field,vec3i(grid),0).r;
        if rho>0.37 {
            let face = abs(fract(grid)-0.5)*(1.0-normal);
            let wire = smoothstep(0.42,0.49,max(face.x,max(face.y,face.z)));
            let shade = dot(normal,vec3f(0.35,1.0,0.58));
            return vec3f(0.16,0.57,0.88)*shade*(1.0-wire*0.73)*rho;
        }
        let fraction = fract(uvw(p)*dims);
        let next = select(fraction,1.0-fraction,rate>vec3f(0))*stride;
        let step = min(next.x,min(next.y,next.z));
        normal = select(vec3f(0),vec3f(1),next<=vec3f(step));
        t += step+0.0001;
    }
    return studio_bg(ray);
}
fn integrate(ray: vec3f,jitter: f32,stage: u32) -> vec3f {
    let interval = intersect(frame.eye.xyz,ray);
    if stage<=2u { return scaffold_view(ray,interval,stage==2u); }
    if stage==3u { return voxels(ray,interval); }
    let mu = clamp(dot(ray,frame.sun.xyz),-1.0,1.0);
    let weights = phases(mu);
    var trans = 1.0;
    var radiance = vec3f(0);
    var depth = 0.0;
    var t = interval.x;
    for(var i=0;i<466;i++) {
        if t>=interval.y || trans<0.003 { break; }
        let ds = min(interval.y-t,0.033+0.0014*t+0.019*max(t-6.0,0.0)*select(0.0,1.0,deck()));
        let p = frame.eye.xyz+ray*(t+ds*jitter);
        let uv = address(p);
        let voxel = textureSampleLevel(field,linear,uv,0);
        t += ds;
        if voxel.r+voxel.b<0.001 {continue;}
        let rho = fine_density(p,voxel);
        if rho<0.001 {continue;}
        var light: vec3f;
        if stage==4u {
            let e = vec2f(0.049,0);
            let n = normalize(vec3f(mass(p-e.xyy)-mass(p+e.xyy),mass(p-e.yxy)-mass(p+e.yxy),mass(p-e.yyx)-mass(p+e.yyx))+0.0001);
            light = vec3f(0.14,0.39,0.48)*(0.5+0.43*n.y)+vec3f(0.38,0.24,0.12)*voxel.b*rho;
        } else if stage==5u {
            let v = textureSampleLevel(visibility,linear,uv,0);
            light = vec3f(v.r+v.a*0.36,v.g*0.69+v.r*0.51,v.b*0.51+v.g*0.3);
        } else {
            light = scatter(p,voxel,rho,weights,stage==6u);
        }
        let tau = ds*rho*frame.right.w*mix(0.14,1.0,smoothstep(0.0,0.8,t));
        let absorbed = trans*(1.0-exp(-tau));
        radiance += absorbed*light;
        depth += absorbed*t;
        trans -= absorbed;
    }
    trans *= smoothstep(0.003,0.008,trans);
    if stage!=7u { return radiance+trans*studio_bg(ray); }
    let sky = atmosphere(ray,mu);
    let travel = depth+trans*select(14.0,32.0,deck());
    let mist = 1.0-exp(-travel*frame.zenith.w*select(0.004,0.025,deck()));
    let horizon = mix(sky.air,frame.horizon.rgb,smoothstep(7.0,27.0,travel));
    radiance = mix(radiance,horizon*(1.0-trans),mist)+sky.background*trans;
    return shafts(ray,mu,travel,jitter,radiance);
}
@compute @workgroup_size(8, 8, 1)
fn trace_main(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(film);
    if any(id.xy>=size) {return;}
    let pixel = vec2f(id.xy)+0.5;
    let seq = frame.sample.x;
    let offset = fract(vec2f(0.75487767,0.56984029)*seq+0.5)-0.5;
    let xy = (2.0*(pixel+offset)-vec2f(size))/f32(size.y);
    let ray = normalize(frame.forward.xyz+frame.forward.w*(xy.x*frame.right.xyz-xy.y*frame.up.xyz));
    let ign = fract(52.982*fract(dot(pixel,vec2f(0.06711056,0.00583715)))+0.618034*seq);
    let split = pixel.x-f32(size.x)*0.5;
    let compare = frame.mode.y>0.5;
    let stage = select(u32(frame.mode.x),7u,compare && split>=0.0);
    var color = integrate(ray,ign,stage);
    color *= max(0.62,1.0-0.065*dot(xy,xy));
    if compare && abs(split)<0.95 {color=vec3f(0.69,0.94,1.0);}
    let previous = textureLoad(history,id.xy,0).rgb;
    textureStore(film,id.xy,vec4f(mix(previous,color,frame.sample.y),1));
}
@vertex fn triangle(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32((i<<1u)&2u),f32(i&2u))*2.0-1.0,0,1);
}
@fragment fn present(@builtin(position) p: vec4f) -> @location(0) vec4f {
    return textureLoad(history,vec2i(p.xy),0);
}
