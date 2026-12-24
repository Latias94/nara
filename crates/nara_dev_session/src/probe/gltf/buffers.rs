use super::*;
use std::io::{Seek, SeekFrom};

pub(crate) struct Buffers<'a> {
    doc: &'a Value,
    data: Vec<Option<Vec<u8>>>,
    scratch_limit: u64,
}
struct Access<'a> {
    bytes: &'a [u8],
    stride: usize,
    count: usize,
    kind: u64,
}
impl Access<'_> {
    fn read<const N: usize>(&self, i: usize) -> Option<[u8; N]> {
        if i >= self.count {
            return None;
        }
        self.bytes
            .get(i.checked_mul(self.stride)?..)?
            .get(..N)?
            .try_into()
            .ok()
    }
    fn index(&self, i: usize) -> Option<usize> {
        Some(match self.kind {
            5121 => self.read::<1>(i)?[0] as usize,
            5123 => u16::from_le_bytes(self.read(i)?) as usize,
            5125 => u32::from_le_bytes(self.read(i)?) as usize,
            _ => return None,
        })
    }
    fn uv(&self, i: usize) -> Option<[f64; 2]> {
        let v = match self.kind {
            5121 => self.read::<2>(i)?.map(f64::from),
            5123 => self
                .read::<4>(i)?
                .as_chunks::<2>()
                .0
                .first_chunk::<2>()?
                .map(|v| f64::from(u16::from_le_bytes(v))),
            5126 => self
                .read::<8>(i)?
                .as_chunks::<4>()
                .0
                .first_chunk::<2>()?
                .map(|v| f64::from(f32::from_le_bytes(v))),
            _ => return None,
        };
        v.iter().all(|x| x.is_finite()).then_some(v)
    }
}

fn embedded(uri: &str, len: usize) -> Option<Vec<u8>> {
    let (header, data) = uri.split_once(',')?;
    if !header.ends_with(";base64") || data.len() != len.div_ceil(3) * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(len);
    let mut bits = 0;
    let mut value = 0u32;
    for c in data.trim_end_matches('=').bytes() {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        value = (value << 6) | u32::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((value >> bits) as u8);
        }
    }
    (out.len() == len).then_some(out)
}

impl<'a> Buffers<'a> {
    pub(crate) fn read(
        path: &Path,
        doc: &'a Value,
        json_len: Option<usize>,
        root: Option<&Path>,
        limits: &ProbeLimits,
    ) -> Self {
        let mut remaining = limits
            .max_decoded_buffer_bytes
            .min(limits.max_worker_ram_bytes / 3)
            .min(limits.max_closure_bytes);
        let data = list(doc, "buffers")
            .iter()
            .enumerate()
            .map(|(i, buf)| {
                let len = index(&buf["byteLength"])?;
                remaining = remaining.checked_sub(len as u64)?;
                let mut file = match buf.get("uri") {
                    Some(v) => {
                        let uri = v.as_str()?;
                        if uri.starts_with("data:") {
                            return embedded(uri, len);
                        }
                        if is_unsafe_companion_uri(uri) {
                            return None;
                        }
                        let p = path.parent()?.join(uri).canonicalize().ok()?;
                        if !p.starts_with(root?) || !p.is_file() {
                            return None;
                        }
                        File::open(p).ok()?
                    }
                    None if i == 0 => {
                        let mut f = File::open(path).ok()?;
                        f.seek(SeekFrom::Start(20 + json_len? as u64)).ok()?;
                        let mut h = [0; 8];
                        f.read_exact(&mut h).ok()?;
                        if &h[4..] != b"BIN\0"
                            || (u32::from_le_bytes(h[..4].try_into().ok()?) as usize) < len
                        {
                            return None;
                        }
                        f
                    }
                    _ => return None,
                };
                if file
                    .metadata()
                    .ok()?
                    .len()
                    .checked_sub(file.stream_position().ok()?)?
                    < len as u64
                {
                    return None;
                }
                let mut bytes = vec![0; len];
                file.read_exact(&mut bytes).ok()?;
                Some(bytes)
            })
            .collect();
        Self {
            doc,
            data,
            scratch_limit: limits.max_worker_ram_bytes / 3,
        }
    }
    fn access(&self, acc: &Value, shape: &str) -> Option<Access<'_>> {
        if acc.get("sparse").is_some() || acc["type"] != shape {
            return None;
        }
        let kind = acc["componentType"].as_u64()?;
        let width = match kind {
            5121 => 1,
            5123 => 2,
            5125 | 5126 => 4,
            _ => return None,
        } * match shape {
            "SCALAR" => 1,
            "VEC2" => 2,
            "VEC3" => 3,
            _ => return None,
        };
        let view = list(self.doc, "bufferViews").get(index(&acc["bufferView"])?)?;
        let offset = |v: &Value| v.get("byteOffset").map_or(Some(0), index);
        let stride = view.get("byteStride").map_or(Some(width), index)?;
        let bytes = self
            .data
            .get(index(&view["buffer"])?)?
            .as_ref()?
            .get(offset(view)?..)?
            .get(..index(&view["byteLength"])?)?
            .get(offset(acc)?..)?;
        let count = index(&acc["count"])?;
        if stride < width
            || count
                .checked_sub(1)?
                .checked_mul(stride)?
                .checked_add(width)?
                > bytes.len()
        {
            return None;
        }
        Some(Access {
            bytes,
            stride,
            count,
            kind,
        })
    }
    pub(crate) fn end_time(&self, acc: &Value) -> Option<f32> {
        let a = self.access(acc, "SCALAR")?;
        let t = f32::from_le_bytes(a.read(a.count - 1)?);
        (a.kind == 5126 && t.is_finite() && t >= 0.).then_some(t)
    }
    pub(crate) fn moves(&self, sampler: &Value) -> Option<bool> {
        let a = self.access(
            list(self.doc, "accessors").get(index(&sampler["output"])?)?,
            "VEC3",
        )?;
        if a.kind != 5126 {
            return None;
        }
        let stride = if sampler["interpolation"] == "CUBICSPLINE" {
            3
        } else {
            1
        };
        let count = a.count.checked_div(stride)?.checked_sub(1)?;
        let sample = |i| {
            let bytes = a.read::<12>(i * stride + stride / 2)?;
            let point = bytes
                .as_chunks::<4>()
                .0
                .first_chunk::<3>()?
                .map(f32::from_le_bytes);
            point.iter().all(|v| v.is_finite()).then_some(point)
        };
        let first = sample(0)?;
        let steps = count.min(32);
        for i in 1..=steps {
            if sample(i * count / steps)? != first {
                return Some(true);
            }
        }
        Some(false)
    }
    pub(super) fn geometry(
        &self,
        p: &Value,
        uv: Option<usize>,
    ) -> Option<([u8; 32], Option<usize>)> {
        let acc = list(self.doc, "accessors");
        let pos = self.access(acc.get(index(&p["attributes"]["POSITION"])?)?, "VEC3")?;
        if pos.kind != 5126 {
            return None;
        }
        let indices = match p.get("indices") {
            Some(v) => Some(self.access(acc.get(index(v)?)?, "SCALAR")?),
            None => None,
        };
        let coords = uv.and_then(|i| self.access(acc.get(i)?, "VEC2"));
        let mode = p["mode"].as_u64().unwrap_or(4);
        let n = indices.as_ref().map_or(pos.count, |a| a.count);
        // Canonicalize byte offsets, stride padding and index width before hashing.
        let size = pos
            .count
            .checked_mul(12)?
            .checked_add(n.checked_mul(4)?)?
            .checked_add(16)?;
        if size as u64 > self.scratch_limit {
            return None;
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).ok()?;
        bytes.extend(mode.to_le_bytes());
        bytes.extend((pos.count as u64).to_le_bytes());
        for i in 0..pos.count {
            bytes.extend(pos.read::<12>(i)?);
        }
        let mut tri = [[0.; 2]; 3];
        let mut bad = 0;
        for i in 0..n {
            let j = match &indices {
                Some(a) => a.index(i)?,
                None => i,
            };
            if j >= pos.count {
                return None;
            }
            bytes.extend((j as u32).to_le_bytes());
            if let Some(coords) = &coords {
                let slot = if mode == 6 && i > 0 {
                    1 + (i - 1) % 2
                } else {
                    i % 3
                };
                tri[slot] = coords.uv(j)?;
                if (mode == 4 && slot == 2) || (matches!(mode, 5 | 6) && i >= 2) {
                    let [[x, y], [a, b], [c, d]] = tri;
                    if ((a - x) * (d - y) - (b - y) * (c - x)).abs() <= 1e-12 {
                        bad += 1;
                    }
                }
            }
        }
        Some((
            nara_asset_core::source::content_digest(&bytes),
            (uv.is_none() || coords.is_some()).then_some(bad),
        ))
    }
}
