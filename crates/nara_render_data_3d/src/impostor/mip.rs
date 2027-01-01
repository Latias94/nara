use super::*;
use nara_core::Color;
use std::collections::VecDeque;

/// Raw area coverage is the independent validity mask. Neither exported alpha
/// (coverage corrected) nor data A (roughness) participates in mask propagation.
#[derive(Clone, Copy, Default)]
pub(super) struct Pixel {
    pub rgb: [u8; 3],
    pub data: [u8; 4],
    pub lighting: [u8; 4],
    pub coverage: f32,
}

fn filter(samples: [Pixel; 4]) -> Pixel {
    let mut total = 0.0;
    let mut rgb = Vec3::ZERO;
    let mut normal = Vec3::ZERO;
    let mut lighting = Vec4::ZERO;
    let mut roughness = 0.0;
    let mut depth = 0.0;
    let mut nearest = 255.0_f32;
    let mut fallback = Vec3::Y;
    for p in samples {
        let w = p.coverage;
        if w == 0.0 {
            continue;
        }
        lighting += Vec4::from_array(p.lighting.map(f32::from)) * w;
        let [r, g, b] = p.rgb;
        let c = Color::from_srgb_u8(r, g, b, 255);
        rgb += Vec3::new(c.r, c.g, c.b) * w;
        let [u, v, z, a] = p.data;
        fallback = decode_impostor_normal([u, v]);
        normal += fallback * w;
        depth += f32::from(z) * w;
        nearest = nearest.min(f32::from(z));
        roughness += f32::from(a) * w;
        total += w;
    }
    if total == 0.0 {
        return Pixel::default();
    }
    rgb /= total;
    let [r, g, b, _] = Color::rgb(rgb.x, rgb.y, rgb.z).to_srgb_u8();
    let [u, v] = encode_impostor_normal(normal.try_normalize().unwrap_or(fallback));
    // Bias the covered mean toward the frontmost valid depth at silhouettes.
    let coverage = total * 0.25;
    let z = nearest + (depth / total - nearest) * coverage;
    Pixel {
        rgb: [r, g, b],
        data: [u, v, z.floor() as u8, (roughness / total).round() as u8],
        lighting: (lighting / total).to_array().map(|v| v.round() as u8),
        coverage,
    }
}

fn downsample(cell: &[Pixel], size: usize) -> Vec<Pixel> {
    let mut next = Vec::with_capacity(size * size / 4);
    for y in (0..size).step_by(2) {
        for x in (0..size).step_by(2) {
            let i = y * size + x;
            next.push(filter([
                cell[i],
                cell[i + 1],
                cell[i + size],
                cell[i + size + 1],
            ]));
        }
    }
    next
}

fn spatial_tie_key(index: usize, size: usize) -> u64 {
    let x = (index % size) as u64;
    let y = (index / size) as u64;
    let mut h = x.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ y.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Preserve the nearest representable number of pixels passing the 0.5
/// threshold. Break equal fractional coverage ties via a deterministic spatial
/// hash to prevent directional silhouette drift across mips.
fn corrected_alpha(cell: &[Pixel], size: usize) -> Vec<u8> {
    let mut alpha: Vec<_> = cell.iter().map(|p| unorm(p.coverage)).collect();
    let mut partial: Vec<_> = (0..cell.len())
        .filter(|&i| cell[i].coverage > 0.0 && cell[i].coverage < 1.0)
        .collect();
    let target = partial
        .iter()
        .map(|&i| f64::from(cell[i].coverage))
        .sum::<f64>()
        .round() as usize;
    partial.sort_by(|&i, &j| {
        cell[j]
            .coverage
            .total_cmp(&cell[i].coverage)
            .then_with(|| spatial_tie_key(i, size).cmp(&spatial_tie_key(j, size)))
    });
    for (rank, i) in partial.into_iter().enumerate() {
        alpha[i] = if rank < target {
            alpha[i].max(128)
        } else {
            alpha[i].min(127)
        };
    }
    alpha
}

// Multi-source flood fill. Copy RGB and both data planes into the gutter,
// never coverage. No address in this routine can reach an adjacent frame.
fn dilate(cell: &mut [Pixel], size: usize) {
    let len = cell.len();
    let mut seen: Vec<_> = cell.iter().map(|p| p.coverage > 0.0).collect();
    let mut queue: VecDeque<_> = (0..cell.len()).filter(|&i| seen[i]).collect();
    while let Some(i) = queue.pop_front() {
        let mut push = |j: usize| {
            if !seen[j] {
                seen[j] = true;
                cell[j].rgb = cell[i].rgb;
                cell[j].data = cell[i].data;
                cell[j].lighting = cell[i].lighting;
                queue.push_back(j);
            }
        };
        if i >= size {
            push(i - size);
        }
        if i % size != 0 {
            push(i - 1);
        }
        if i % size + 1 < size {
            push(i + 1);
        }
        if i + size < len {
            push(i + size);
        }
    }
}

pub(super) fn write_frame(
    c: OctahedralImpostorBakeConfig,
    layers: u32,
    column: u32,
    row: u32,
    mut cell: Vec<Pixel>,
    color: &mut [u8],
    data: &mut [u8],
) {
    let mut size = c.cell_size as usize;
    let mut offset = 0;
    loop {
        let height = size * c.grid_size as usize;
        let stride = height * layers as usize;
        let alpha = corrected_alpha(&cell, size);
        dilate(&mut cell, size);
        for (i, p) in cell.iter().enumerate() {
            let x = column as usize * size + i % size;
            let y = row as usize * size + i / size;
            let dest = offset + 4 * (y * stride + x);
            color[dest..dest + 3].copy_from_slice(&p.rgb);
            color[dest + 3] = alpha[i];
            let top = offset + dest;
            let bottom = top + stride * height * 4;
            data[top..top + 4].copy_from_slice(&p.data);
            data[bottom..bottom + 4].copy_from_slice(&p.lighting);
        }
        if size == 1 {
            break;
        }
        cell = downsample(&cell, size);
        offset += stride * height * 4;
        size /= 2;
    }
}
