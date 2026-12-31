//! Propagate known lanes in topological order. Even a partly dynamic vector can
//! prove a component-wise domain violation, e.g. a composed divisor (u, 0, v).
use super::*;

impl ShaderValueType {
    pub(super) fn width(self) -> usize {
        match self {
            Self::Bool | Self::Float => 1,
            Self::Vec2 => 2,
            Self::Vec3 => 3,
            Self::Vec4 => 4,
        }
    }
}

pub(super) const NORMALIZE_MIN_LEN_SQ: f32 = 1e-12;

fn flush(v: f32) -> f32 {
    if v.is_subnormal() { 0. } else { v }
}

// Scale by an exact power of two before squaring. A scaled squared length of
// one represents 2^128, beyond the finite range of the original dot product.
fn normalized_lane(mut input: [f32; 4], i: usize) -> f32 {
    if input
        .iter()
        .any(|v| !v.is_finite() || v.abs() >= f32::from_bits(0x5f80_0000))
    {
        return 0.;
    }
    let large = input.iter().any(|v| v.abs() >= f32::from_bits(0x5e80_0000));
    if large {
        input = input.map(|v| flush(v * f32::from_bits(0x1f80_0000)));
    }
    let len2 = input.iter().fold(0., |sum, v| sum + v * v);
    if (large && len2 >= 1.) || (!large && len2 <= NORMALIZE_MIN_LEN_SQ) {
        return 0.;
    }
    flush(input[i] / len2.sqrt())
}

type Lanes = Vec<Option<f32>>;

impl ShaderGraphIr {
    pub(super) fn validate_constants(&self, plan: &mut Plan) -> Result<(), Error> {
        let mut values = BTreeMap::new();
        for &id in &plan.order {
            let Some(ty) = plan.types[&id] else { continue };
            let op = &self.nodes[&id];
            let mut result = Vec::with_capacity(ty.width());
            for lane in 0..ty.width() {
                let value = op.constant_lane(id, lane, &values)?;
                if value.is_some_and(|v| !v.is_finite()) {
                    return Err(Error::NonFinite(id));
                }
                result.push(value);
            }
            if matches!(op, Normalize(_))
                && let Some(folded) = result.iter().copied().collect::<Option<Vec<_>>>()
            {
                plan.normalized.insert(id, folded);
            }
            values.insert(id, result);
        }
        Ok(())
    }
}

impl ShaderNodeOp {
    fn constant_lane(
        &self,
        id: ShaderNodeId,
        i: usize,
        values: &BTreeMap<ShaderNodeId, Lanes>,
    ) -> Result<Option<f32>, Error> {
        let get = |p: Port| &values[&p.node];
        let lane = |p| get(p)[if get(p).len() == 1 { 0 } else { i }];
        let pair = |a, b| lane(a).zip(lane(b));
        let dot = |a, b| {
            get(a)
                .iter()
                .zip(get(b))
                .try_fold(0., |sum, (x, y)| Some(sum + (*x)? * (*y)?))
        };
        let power = |base: f32, exponent: f32| {
            let negative_zero = exponent.to_bits() == (-0.0_f32).to_bits();
            if (base < 0. && (exponent.fract() != 0. || negative_zero))
                || (base == 0. && exponent <= 0.)
            {
                Err(Error::InvalidDomain(id))
            } else {
                Ok(base.powf(exponent))
            }
        };
        Ok(match *self {
            ConstFloat(v) => Some(v),
            ConstBool(v) => Some(u8::from(v) as f32),
            ConstVec2(v) => Some(v[i]),
            ConstVec3(v) => Some(v[i]),
            ConstVec4(v) => Some(v[i]),
            Add(a, b) => pair(a, b).map(|(x, y)| x + y),
            Sub(a, b) => pair(a, b).map(|(x, y)| x - y),
            Mul(a, b) => pair(a, b).map(|(x, y)| x * y),
            Div(a, b) => {
                if lane(b) == Some(0.) {
                    return Err(Error::InvalidDomain(id));
                }
                pair(a, b).map(|(x, y)| x / y)
            }
            Pow(a, b) => pair(a, b).map(|(x, y)| power(x, y)).transpose()?,
            Mix(a, b, t) => pair(a, b)
                .zip(lane(t))
                .map(|((x, y), t)| x * (1. - t) + y * t),
            Clamp(a, b, c) => {
                if pair(b, c).is_some_and(|(lo, hi)| lo > hi) {
                    return Err(Error::InvalidDomain(id));
                }
                pair(b, c).zip(lane(a)).map(|((lo, hi), x)| x.clamp(lo, hi))
            }
            Smoothstep(a, b, c) => {
                if pair(a, b).is_some_and(|(lo, hi)| lo >= hi) {
                    return Err(Error::InvalidDomain(id));
                }
                pair(a, b).zip(lane(c)).map(|((lo, hi), x)| {
                    let half_lo = lo * 0.5;
                    let half_hi = hi * 0.5;
                    let half_span = half_hi - half_lo;
                    if half_span <= 5e-7 {
                        return f32::from(u8::from(x >= lo));
                    }
                    let t = ((x * 0.5 - half_lo) / half_span).clamp(0., 1.);
                    t * t * (3. - 2. * t)
                })
            }
            Saturate(a) => lane(a).map(|v| v.clamp(0., 1.)),
            Sin(a) => lane(a).map(f32::sin),
            Cos(a) => lane(a).map(f32::cos),
            Dot(a, b) => dot(a, b),
            Length(a) => dot(a, a).map(f32::sqrt),
            Cross(a, b) => {
                let j = (i + 1) % 3;
                let k = (i + 2) % 3;
                get(a)[j]
                    .zip(get(b)[k])
                    .zip(get(a)[k].zip(get(b)[j]))
                    .map(|((x, y), (z, w))| x * y - z * w)
            }
            Normalize(a) => {
                let mut input = [0.; 4];
                for (target, lane) in input.iter_mut().zip(get(a)) {
                    let Some(v) = *lane else { return Ok(None) };
                    *target = flush(v);
                }
                Some(normalized_lane(input, i))
            }
            Fresnel {
                normal,
                view_dir,
                power: exponent,
            } => {
                if lane(exponent).is_some_and(|y| y < 0.) {
                    return Err(Error::InvalidDomain(id));
                }
                dot(normal, view_dir)
                    .zip(lane(exponent))
                    .map(|(x, y)| power(1. - x.clamp(0., 1.), y))
                    .transpose()?
            }
            Swizzle { value, ref mask } => {
                let index = b"xyzwrgba"
                    .iter()
                    .position(|&c| c == mask.as_bytes()[i])
                    .expect("validated swizzle")
                    % 4;
                get(value)[index]
            }
            ComposeVec3(a, b, c) => lane([a, b, c][i]),
            ComposeVec4(a, b, c, d) => lane([a, b, c, d][i]),
            Select { condition, yes, no } => match lane(condition) {
                Some(0.) => lane(no),
                Some(_) => lane(yes),
                None if lane(yes) == lane(no) => lane(yes),
                None => None,
            },
            Uv
            | WorldPos
            | WorldNormal
            | ViewDir
            | Time
            | WindPhase
            | InstanceData
            | UniformParam(_)
            | SampleTexture2d { .. }
            | VertexDisplaceOutput { .. }
            | SurfaceOutput { .. } => None,
        })
    }
}
