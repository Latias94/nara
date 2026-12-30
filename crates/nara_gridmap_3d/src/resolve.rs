use crate::{GridCellCoord as P, GridMap3dError as E, *};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedAnchor {
    pub coord: P,
    pub value: GridCellValue,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolvedCell {
    #[default]
    Air,
    Unavailable,
    Occupied {
        anchor: ResolvedAnchor,
        local: [u8; 3],
    },
}
impl ResolvedCell {
    pub fn anchor(self) -> Option<ResolvedAnchor> {
        if let Self::Occupied { anchor, .. } = self {
            Some(anchor)
        } else {
            None
        }
    }
}
pub struct ResolverContext<'a> {
    pub(crate) map: &'a GridMap3d,
}
impl ResolverContext<'_> {
    pub fn authored(&self, p: P) -> ResolvedCell {
        let Some((coord, value)) = self.map.anchor_at(p) else {
            return if self.map.residency(p.chunk_coord()) == ChunkResidency::Loaded {
                ResolvedCell::Air
            } else {
                ResolvedCell::Unavailable
            };
        };
        let local = if coord == p {
            [0; 3]
        } else {
            let t = self.map.topology;
            let delta = self
                .map
                .packed(p)
                .unwrap()
                .offset()
                .unwrap()
                .map(|d| -i32::from(d));
            value
                .orientation
                .inverse(t)
                .unwrap()
                .transform_offset(t, delta)
                .unwrap()
                .map(|d| d as u8)
        };
        ResolvedCell::Occupied {
            anchor: ResolvedAnchor { coord, value },
            local,
        }
    }
    pub fn palette(&self) -> &GridCellPalette {
        &self.map.palette
    }
}
pub trait GridResolver {
    fn resolve_cell(&self, context: &ResolverContext<'_>, coord: P) -> ResolvedCell;
}
/// First matching rule wins. Only authored neighbors participate.
#[derive(Clone, Debug, Default)]
pub struct RuleTileResolver {
    pub rules: Vec<RuleTile>,
}
#[derive(Clone, Copy, Debug)]
pub struct RuleTile {
    pub ruleset_id: u16,
    pub required: u8,
    pub forbidden: u8,
    pub target: PaletteId,
    pub yaw: Yaw4,
}
impl GridResolver for RuleTileResolver {
    fn resolve_cell(&self, ctx: &ResolverContext<'_>, p: P) -> ResolvedCell {
        let original = ctx.authored(p);
        let Some(mut a) = original.anchor() else {
            return original;
        };
        let Some(VisualRepr::AutoTileLogical { ruleset_id, .. }) =
            ctx.palette().get(a.value.palette_id).map(|e| e.visual)
        else {
            return original;
        };
        let mut bits = 0;
        for f in CubeFace::ALL {
            if p.neighbor(f).and_then(|q| ctx.map.cell(q)).is_some() {
                bits |= 1 << f as u8
            }
        }
        for rule in &self.rules {
            if rule.ruleset_id == ruleset_id
                && bits & rule.required == rule.required
                && bits & rule.forbidden == 0
            {
                a.value.palette_id = rule.target;
                a.value.orientation = GridOrientation::from_yaw4(rule.yaw);
                return ResolvedCell::Occupied {
                    anchor: a,
                    local: [0; 3],
                };
            }
        }
        original
    }
}
impl GridMap3d {
    pub fn set_rules(&mut self, rules: RuleTileResolver) -> Result<(), E> {
        if self.topology != GridTopology::Cube {
            return Err(E::UnsupportedTopology);
        }
        for r in &rules.rules {
            if (r.required | r.forbidden) > 63
                || r.required & r.forbidden != 0
                || !self.palette.get(r.target).is_some_and(|e| {
                    e.footprint == [1; 3] && matches!(e.visual, VisualRepr::ProceduralBlock { .. })
                })
            {
                return Err(E::InvalidEntry(r.target.get()));
            }
        }
        self.rules_revision = crate::map::next(self.rules_revision)?;
        self.rules = rules;
        for ch in self.chunks.values_mut() {
            ch.dirty = ChunkDirtyDomains::ALL
        }
        Ok(())
    }
    pub fn resolver_context(&self) -> ResolverContext<'_> {
        ResolverContext { map: self }
    }
    pub fn resolve_cell(&self, p: P) -> ResolvedCell {
        self.rules.resolve_cell(&self.resolver_context(), p)
    }
}
