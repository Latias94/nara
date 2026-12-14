use std::collections::BTreeMap;

use nara_core::Vec2;

use super::{Components, MeshBuilder3d, MeshBuilderError, edges};

#[derive(Clone, Copy)]
struct Chart {
    min: Vec2,
    max: Vec2,
}

impl Chart {
    fn extent(self) -> [f64; 2] {
        (self.max.as_dvec2() - self.min.as_dvec2()).to_array()
    }
}

impl MeshBuilder3d {
    /// Shelf-packs the UV0 islands of each material into a square UV1 atlas, preserving UV0.
    /// Charts must already be unwrapped; this does not cut or unwrap a connected surface.
    /// `padding` is a texel gutter on each side of each chart at the specified resolution.
    pub fn pack_uv_atlas(
        &mut self,
        side: u32,
        padding: u32,
    ) -> Result<&mut Self, MeshBuilderError> {
        self.validate_faces()?;
        if !(1..=16_384).contains(&side) || padding > (side - 1) / 2 {
            return Err(MeshBuilderError::InvalidInput(
                "invalid UV atlas size or padding",
            ));
        }
        let mut islands = Components::new(self.faces.len());
        let mut first_face = BTreeMap::new();
        for (index, face) in self.faces.iter().enumerate() {
            for (first, second) in edges(face.vertices) {
                let edge = (face.group, face.vertices[first], face.vertices[second]);
                islands.join(*first_face.entry(edge).or_insert(index), index);
            }
        }
        let mut slots = BTreeMap::new();
        let mut charts = Vec::new();
        let mut chart_ids = Vec::with_capacity(self.faces.len());
        for (index, face) in self.faces.iter().enumerate() {
            let slot = *slots.entry(islands.root(index)).or_insert_with(|| {
                let slot = charts.len();
                charts.push(Chart {
                    min: Vec2::splat(f32::INFINITY),
                    max: Vec2::splat(f32::NEG_INFINITY),
                });
                slot
            });
            chart_ids.push(slot);
            for vertex in face.vertices {
                let uv = self.vertices[vertex].uv;
                charts[slot].min = charts[slot].min.min(uv);
                charts[slot].max = charts[slot].max.max(uv);
            }
        }
        let placed = pack(&charts, side, padding).ok_or(MeshBuilderError::InvalidInput(
            "UV atlas is too small for the chart gutters",
        ))?;
        let mut copies = BTreeMap::new();
        let mut next = Vec::new();
        let mut faces = self.faces.clone();
        for (face, chart_id) in faces.iter_mut().zip(chart_ids) {
            let chart = charts[chart_id];
            let (origin, extent) = placed[chart_id];
            for index in &mut face.vertices {
                *index = *copies.entry((*index, chart_id)).or_insert_with(|| {
                    let mut vertex = self.vertices[*index];
                    let uv = (vertex.uv.as_dvec2() - chart.min.as_dvec2()).to_array();
                    let source_extent = chart.extent();
                    vertex.uv1 = Some(Vec2::from_array(std::array::from_fn(|axis| {
                        let fraction = if source_extent[axis] > 0.0 {
                            uv[axis] / source_extent[axis]
                        } else {
                            0.5
                        };
                        ((f64::from(origin[axis] + padding) + fraction * f64::from(extent[axis]))
                            / f64::from(side)) as f32
                    })));
                    let slot = next.len();
                    next.push(vertex);
                    slot
                });
            }
        }
        self.vertices = next;
        self.faces = faces;
        Ok(self)
    }
}

type Placement = ([u32; 2], [u32; 2]);

fn pack(charts: &[Chart], side: u32, padding: u32) -> Option<Vec<Placement>> {
    let extents = charts
        .iter()
        .map(|chart| chart.extent())
        .collect::<Vec<_>>();
    let largest = extents.iter().flatten().copied().fold(0.0f64, f64::max);
    let mut order = (0..charts.len()).collect::<Vec<_>>();
    order.sort_unstable_by(|&left, &right| {
        extents[right][1]
            .total_cmp(&extents[left][1])
            .then(extents[right][0].total_cmp(&extents[left][0]))
            .then(left.cmp(&right))
    });
    let gutter = padding * 2;
    let attempt = |scale: f64| {
        let mut placements = vec![([0; 2], [0; 2]); charts.len()];
        let (mut column, mut row, mut height) = (0, 0, 0);
        for &slot in &order {
            let extent = extents[slot].map(|dimension| ((dimension * scale).ceil() as u32).max(1));
            let [width, rows] = extent.map(|dimension| dimension + gutter);
            if width > side || rows > side {
                return None;
            }
            if column + width > side {
                column = 0;
                row += height;
                height = 0;
            }
            if row + rows > side {
                return None;
            }
            placements[slot] = ([column, row], extent);
            column += width;
            height = height.max(rows);
        }
        Some(placements)
    };
    let mut best = attempt(0.0)?;
    if largest > 0.0 {
        let (mut low, mut high) = (0.0, f64::from(side - gutter) / largest);
        for _ in 0..24 {
            let scale = f64::midpoint(low, high);
            if let Some(placed) = attempt(scale) {
                low = scale;
                best = placed;
            } else {
                high = scale;
            }
        }
    }
    Some(best)
}
