//! Composite visible cels in group and z order under a shared pixel budget.
use super::{
    AsepriteBlendMode, AsepriteLayerKind, AsepriteLayerRole, Cel, Invalid, Parsed, Sprite, charge,
};
use std::collections::{BTreeMap, BTreeSet};

fn mul(a: u8, b: u8) -> u8 {
    ((a as u32 * b as u32 + 127) / 255) as u8
}
impl AsepriteBlendMode {
    pub(super) fn read(code: u16) -> Parsed<Self> {
        use AsepriteBlendMode::*;
        Ok(match code {
            0 => Normal,
            1 => Multiply,
            2 => Screen,
            3 => Overlay,
            4 => Darken,
            5 => Lighten,
            6 => ColorDodge,
            7 => ColorBurn,
            8 => HardLight,
            10 => Difference,
            11 => Exclusion,
            16 => Addition,
            17 => Subtract,
            18 => Divide,
            _ => return Err(Invalid("unsupported Aseprite blend mode")),
        })
    }
    fn component(self, d: u8, s: u8) -> u8 {
        use AsepriteBlendMode::*;
        let hard = |a: u8, b: u8| {
            if b < 128 {
                mul(a, 2 * b)
            } else {
                255 - mul(255 - a, 2 * (255 - b))
            }
        };
        let divide = |a: u8, b: u8| {
            if a == 0 {
                0
            } else if a >= b {
                255
            } else {
                ((a as u32 * 255 + b as u32 / 2) / b as u32) as u8
            }
        };
        match self {
            Normal => s,
            Multiply => mul(d, s),
            Screen => 255 - mul(255 - d, 255 - s),
            Overlay => hard(s, d),
            HardLight => hard(d, s),
            Darken => d.min(s),
            Lighten => d.max(s),
            ColorDodge => divide(d, 255 - s),
            ColorBurn => 255 - divide(255 - d, s),
            Difference => d.abs_diff(s),
            Exclusion => mul(d, 255 - s) + mul(s, 255 - d),
            Addition => d.saturating_add(s),
            Subtract => d.saturating_sub(s),
            Divide => divide(d, s),
        }
    }
    // Straight alpha source-over, with the blend function restricted to overlap.
    fn over(self, d: &mut [u8], s: [u8; 4], opacity: u8) {
        let a = u32::from(mul(s[3], opacity));
        if a == 0 {
            return;
        }
        let b = u32::from(d[3]);
        let total = a * 255 + b * (255 - a);
        for i in 0..3 {
            let color = u32::from(d[i]) * b * (255 - a)
                + u32::from(s[i]) * a * (255 - b)
                + u32::from(self.component(d[i], s[i])) * a * b;
            d[i] = ((color + total / 2) / total) as u8;
        }
        d[3] = ((total + 127) / 255) as u8;
    }
}

struct Composite<'a> {
    sprite: &'a Sprite,
    cels: &'a BTreeMap<usize, Cel>,
    children: BTreeMap<Option<usize>, Vec<usize>>,
    role: AsepriteLayerRole,
}
impl Composite<'_> {
    fn paint(&self, parent: Option<usize>, out: &mut [u8], work: &mut usize) -> Parsed<()> {
        let Some(children) = self.children.get(&parent) else {
            return Ok(());
        };
        let [w, h] = self.sprite.size;
        for &index in children {
            let layer = &self.sprite.layers[index];
            if layer.kind == AsepriteLayerKind::Group {
                if self.sprite.flags & 2 == 0 {
                    self.paint(Some(index), out, work)?;
                } else {
                    charge(work, out.len() / 4)?;
                    let mut group = vec![0; out.len()];
                    self.paint(Some(index), &mut group, work)?;
                    for (d, &s) in out
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(group.as_chunks::<4>().0)
                    {
                        layer.blend.over(d, s, layer.opacity);
                    }
                }
                continue;
            }
            if layer.role != self.role {
                continue;
            }
            let Some(cel) = self.cels.get(&index) else {
                continue;
            };
            let opacity = mul(cel.opacity, layer.opacity);
            let image = &cel.image;
            charge(work, image.pixels.len() / self.sprite.bpp)?;
            for (i, p) in image.pixels.chunks_exact(self.sprite.bpp).enumerate() {
                let x = i as i32 % image.width as i32 + i32::from(cel.x);
                let y = i as i32 / image.width as i32 + i32::from(cel.y);
                if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                    continue;
                }
                let rgba = match *p {
                    [r, g, b, a] => [r, g, b, a],
                    [g, a] => [g, g, g, a],
                    [idx] if idx == self.sprite.transparent && layer.flags & 8 == 0 => continue,
                    [idx] => *self
                        .sprite
                        .palette
                        .get(idx as usize)
                        .ok_or(Invalid("Aseprite palette index"))?,
                    _ => return Err(Invalid("invalid Aseprite color depth")),
                };
                let pos = ((y as u32 * w + x as u32) * 4) as usize;
                layer.blend.over(&mut out[pos..pos + 4], rgba, opacity);
            }
        }
        Ok(())
    }
}

impl Sprite {
    pub(super) fn composite(
        &mut self,
        cels: &BTreeMap<usize, Cel>,
    ) -> Parsed<BTreeMap<AsepriteLayerRole, Vec<u8>>> {
        let mut roles = BTreeSet::from([AsepriteLayerRole::Albedo]);
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for (i, layer) in self.layers.iter().enumerate().filter(|(_, l)| l.visible) {
            children.entry(layer.parent).or_default().push(i);
            if layer.kind == AsepriteLayerKind::Normal {
                roles.insert(layer.role);
            }
        }
        for group in children.values_mut() {
            group.sort_unstable_by_key(|&i| {
                let z = cels.get(&i).map_or(0, |c| i32::from(c.z));
                (i as i32 + z, z)
            });
        }
        let mut images = BTreeMap::new();
        let mut work = self.work_left;
        let mut composite = Composite {
            sprite: self,
            cels,
            children,
            role: AsepriteLayerRole::Albedo,
        };
        for role in roles {
            composite.role = role;
            let pixels = (self.size[0] * self.size[1]) as usize;
            charge(&mut work, pixels)?;
            let mut out = vec![0; pixels * 4];
            composite.paint(None, &mut out, &mut work)?;
            images.insert(role, out);
        }
        self.work_left = work;
        Ok(images)
    }
}
