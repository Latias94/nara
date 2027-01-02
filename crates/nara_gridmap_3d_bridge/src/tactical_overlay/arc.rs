use super::*;
use nara_gridmap_3d::ColumnCoord;

fn required_lift(t: f32, base: f32, floor: f32) -> f32 {
    // Endpoints are pinned. A rounding difference there cannot be corrected by lift.
    let bow = 4. * t * (1. - t);
    if bow > 0. && floor > base {
        (floor - base) / bow
    } else {
        0.
    }
}

impl TacticalOverlayBuilder<'_> {
    /// A quadratic sampled as disjoint ribbon chords. Solve the lift against
    /// both ends of every chord touching a floor, including the landing lip.
    /// Testing just the midpoint would let the straight GPU triangles cut steps.
    pub(super) fn arc(
        &self,
        mesh: &mut TacticalOverlayMesh,
        from: Span,
        to: Span,
    ) -> Result<(), Error> {
        let (a, b) = (self.center(from)?, self.center(to)?);
        let size = self.graph.cell_size();
        let unit = size.x.min(size.z);
        let da = i64::from(to.column.a) - i64::from(from.column.a);
        let db = i64::from(to.column.b) - i64::from(from.column.b);
        let length = da.abs().max(db.abs());
        let vertical = length == 0;
        let count = (length * 6).max(8);
        if count > 16384 {
            return Err(Error::EditBudgetExceeded);
        }
        let side = if vertical {
            Vec3::Z
        } else {
            Vec3::new(a.z - b.z, 0., b.x - a.x)
                .try_normalize()
                .ok_or(Error::InvalidOverlayGeometry)?
        } * (unit * 0.033);
        // Leave gaps only between dashes. Both waypoint centers must be reached.
        let units = (count - 1) as f64 + 0.65;
        let interval = |i: i64| [i as f64 / units, (i as f64 + 0.65) / units];
        let mut lift = 0.32 * size.y;
        if vertical {
            // Bow around intervening decks in a stacked tower. The outer X
            // radius bounds both hex orientations. Eight or more dashes keep
            // the linear chord within 9% of the quadratic at every crossing.
            lift = unit * 0.28;
            let radius = size.x
                * if self.graph.topology().is_hex() {
                    1.
                } else {
                    0.5
                };
            let low = from.floor_substeps.min(to.floor_substeps);
            let high = from.floor_substeps.max(to.floor_substeps);
            let column = self
                .graph
                .column(from.column)
                .ok_or(Error::InvalidTacticalSpan(from))?;
            for floor in &column.floors {
                if floor.floor_substeps <= low || floor.floor_substeps >= high {
                    continue;
                }
                let t = (self.height(floor.floor_substeps) - self.lift(7) - a.y) / (b.y - a.y);
                if t > 0. && t < 1. {
                    lift = lift.max(1.12 * radius / (4. * t * (1. - t)));
                }
            }
        } else {
            for i in 0..count {
                let ts = interval(i);
                let floor = self.chord_floor(from, to, [da, db], ts);
                for t in ts {
                    let t = t as f32;
                    let base = a.lerp(b, t).y;
                    lift = lift.max(required_lift(t, base, floor));
                }
            }
        }
        if !lift.is_finite() {
            return Err(Error::InvalidOverlayGeometry);
        }
        let ceiling = self
            .style
            .floor_cutaway_max_substeps
            .map_or(f32::INFINITY, |h| self.height(h));
        let point = |t: f32| {
            let mut p = a.lerp(b, t);
            let bow = 4. * t * (1. - t);
            if vertical {
                p.x += bow * lift;
            } else {
                p.y += bow * lift;
            }
            p.y = p.y.min(ceiling) + self.lift(7);
            p
        };
        for i in 0..count {
            let [s, t] = interval(i).map(|x| x as f32);
            let (p, q) = (point(s), point(t));
            let mut quad = [
                (p - side, Vec2::new(s, 0.)),
                (p + side, Vec2::new(s, 1.)),
                (q + side, Vec2::new(t, 1.)),
                (q - side, Vec2::new(t, 0.)),
            ];
            let color = Vec4::new(1., 0.96, 0.64, 1.);
            mesh.polygon(&quad, color, TacticalPatternKind::DottedArc)?;
            if vertical {
                // Keep the same diagonal and UVs, with separate opposing normals.
                quad.swap(1, 3);
                mesh.polygon(&quad, color, TacticalPatternKind::DottedArc)?;
            }
        }
        Ok(())
    }

    fn height(&self, h: i64) -> f32 {
        (h as f64 / TACTICAL_SUBSTEPS_PER_CELL as f64 * f64::from(self.graph.cell_size().y)) as f32
    }

    fn chord_floor(&self, from: Span, to: Span, [da, db]: [i64; 2], [s, t]: [f64; 2]) -> f32 {
        // Each chord spans < 1/6 axial cell. The expanded face slabs below
        // include both the chord's half extent and the ribbon's half width.
        let (mid, half) = ((s + t) * 0.5, (t - s) * 0.5);
        let x = f64::from(from.column.a) + da as f64 * mid;
        let z = f64::from(from.column.b) + db as f64 * mid;
        let mut high = f32::NEG_INFINITY;
        for a in (x.round() as i32).saturating_sub(1)..=(x.round() as i32).saturating_add(1) {
            for b in (z.round() as i32).saturating_sub(1)..=(z.round() as i32).saturating_add(1) {
                let hit = |u: i64, v: i64| {
                    let distance = u as f64 * (x - f64::from(a)) + v as f64 * (z - f64::from(b));
                    distance.abs() <= 1.08 + (u * da + v * db).abs() as f64 * half
                };
                let overlaps = if self.graph.topology().is_hex() {
                    hit(2, 1) && hit(1, 2) && hit(1, -1)
                } else {
                    hit(2, 0) && hit(0, 2)
                };
                if !overlaps {
                    continue;
                }
                let col = ColumnCoord { a, b };
                let y = if col == from.column {
                    from.floor_substeps
                } else if col == to.column {
                    to.floor_substeps
                } else if let Some(floor) = self
                    .graph
                    .column(col)
                    .and_then(|c| c.floors.iter().rev().find(|f| self.visible(f.id)))
                {
                    floor.floor_substeps
                } else {
                    continue;
                };
                high = high.max(self.height(y));
            }
        }
        high
    }
}

#[test]
fn pinned_endpoints_ignore_one_ulp_of_floor_rounding() {
    let floor = 1.6_f32;
    for t in [0., 1.] {
        assert_eq!(required_lift(t, floor.next_down(), floor), 0.);
    }
    assert!(required_lift(0.5, floor.next_down(), floor) > 0.);
}
