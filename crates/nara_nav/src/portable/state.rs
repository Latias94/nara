use super::*;
use crate::{repath::*, traversal::*};
macro_rules! newtypes {
    ($($t:ty),+) => {$(
        impl Wire for $t {
            fn write(&self,w:&mut Writer)->Result<()> { w.put(&self.0) }
            fn read(r:&mut Reader<'_>)->Result<Self> { Ok(Self(r.get()?)) }
        }
    )+};
}
newtypes!(
    NavAreaMask,
    NavObstacleIsland,
    id::IslandId,
    id::ObstacleId,
    id::IslandIncarnation,
    id::SurfaceSheetId,
    id::LogicalFaceId,
    id::OffMeshLinkId,
    id::TopologyRevision,
    id::AdmissionRevision,
    id::PoseRevision
);
impl Wire for NavAreaId {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.0)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let a = r.get::<u8>()?;
        check(a < 64)?;
        Ok(Self(a))
    }
}
impl Wire for id::TileCoord {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&(self.0, self.1))
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self(r.get()?, r.get()?))
    }
}
record!(id::LinkCrossingKey, link, reverse, from, to);
record!(id::SurfaceKey, island, incarnation, tile, sheet, face);
record!(
    hodox::NavChangeSet,
    admission,
    topology,
    pose,
    moved,
    tile_keys,
    links
);
record!(NavRepathConfig, searches_per_tick);
record!(RepathPolicy, area_mask, max_snap_distance, auto_repath);
impl Wire for NavQueryFilter {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.area_mask)?;
        w.put(&self.overrides)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let mut f = Self {
            area_mask: r.get()?,
            ..Default::default()
        };
        for i in 0..64 {
            if let Some(cost) = r.get()? {
                f.set_area_cost(NavAreaId(i), cost).map_err(|_| Invalid)?
            }
        }
        Ok(f)
    }
}
impl Wire for id::AgentProfile {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&[
            self.radius(),
            self.height(),
            self.max_climb(),
            self.max_slope_rad(),
        ])
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Self::new(r.get()?, r.get()?, r.get()?, r.get()?).ok_or(Invalid)
    }
}
macro_rules! vector {
    ($($t:ty),+) => {$(
        impl Wire for $t {
            fn write(&self,w:&mut Writer)->Result<()> { w.put(&self.to_array()) }
            fn read(r:&mut Reader<'_>)->Result<Self> { Ok(Self::from_array(r.get()?)) }
        }
    )+};
}
vector!(
    glam::Vec2,
    glam::DVec2,
    glam::Vec3,
    glam::DVec3,
    hodox::verim::DVec2,
    hodox::verim::DVec3
);
record!(hodox::verim::Vec3, x, y, z);
// Wire order is independent of Rust discriminants.
macro_rules! tags {
    ($t:ty, $($v:ident),+) => {
        impl Wire for $t {
            fn write(&self, w:&mut Writer)->Result<()> {
                let values = [$(Self::$v),+];
                w.put(&(values.iter().position(|v|v==self).ok_or(Invalid)? as u8))
            }
            fn read(r:&mut Reader<'_>)->Result<Self> {
                [$(Self::$v),+].get(r.get::<u8>()? as usize).copied().ok_or(Invalid)
            }
        }
    };
}
tags!(
    NavTraversalKind,
    Linear,
    Jump,
    Ladder,
    MovingPlatform,
    External
);
tags!(MotionMode, Manual, Velocity, Transform);
tags!(OffMeshLinkPolicy, Open, DrainOnly, Closed);
tags!(hodox::filter::OffMeshLinkPolicy, Open, DrainOnly, Closed);
impl Wire for PathOutcome {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.digest_tag())
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        [
            Self::Complete,
            Self::Partial,
            Self::Invalidated { was_partial: false },
            Self::Invalidated { was_partial: true },
            Self::Unreachable,
        ]
        .get(r.get::<u8>()? as usize)
        .copied()
        .ok_or(Invalid)
    }
}
impl Wire for Priority {
    fn write(&self, w: &mut Writer) -> Result<()> {
        match self {
            Self::Initial => w.put(&0u8),
            Self::Serviced(t, i) | Self::Deferred(t, i) => {
                w.put(&(1 + u8::from(matches!(self, Self::Deferred(..)))))?;
                w.put(&(*t, *i))
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Initial),
            1 => Ok(Self::Serviced(r.get()?, r.get()?)),
            2 => Ok(Self::Deferred(r.get()?, r.get()?)),
            _ => Err(Invalid),
        }
    }
}
impl Wire for RepathBudget {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&self.tick)?;
        w.put(&self.config)?;
        w.put(&self.attempts)?;
        w.rows(&self.history)
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            tick: r.get()?,
            config: r.get()?,
            attempts: r.get()?,
            history: r.rows()?,
        })
    }
}
impl<V: Wire> Wire for NavLinkAnchor<V> {
    fn write(&self, w: &mut Writer) -> Result<()> {
        match self {
            Self::World(p) => {
                w.put(&false)?;
                w.put(p)
            }
            Self::EntityLocal { entity, offset } => {
                w.put(&true)?;
                w.put(entity)?;
                w.put(offset)
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Ok(if r.get()? {
            Self::EntityLocal {
                entity: r.get()?,
                offset: r.get()?,
            }
        } else {
            Self::World(r.get()?)
        })
    }
}
macro_rules! dimension {
    ($state:ty, $v:ty, $p:ty, $retreat:ty) => {
        impl Wire for $state {
            fn write(&self, w: &mut Writer) -> Result<()> {
                w.put(&self.budget)?;
                w.rows(&self.attachments)?;
                w.rows(&self.previous)
            }
            fn read(r: &mut Reader<'_>) -> Result<Self> {
                Ok(Self { budget: r.get()?, attachments: r.rows()?, previous: r.rows()? })
            }
        }
        record!(Retreat<$retreat>, anchor, last_position);
        record!(LinkMotion<$p>, anchors, last, published, kind, kind_overridden, revision, ready);
        record!(ActiveOffMeshLink<$v>, id, start, end, progress, tag, area);
        record!(Resumed<$v, $p>, link, reverse, kind, ready, external_pose, bound,
            pending_pose, launch, start, end, after_exit);
    };
}
#[cfg(feature = "2d")]
dimension!(NavSteeringState2d, glam::Vec2, glam::DVec2, glam::Vec2);
#[cfg(feature = "3d")]
dimension!(NavSteeringState3d, glam::Vec3, glam::DVec3, glam::DVec3);
#[cfg(feature = "3d")]
newtypes!(NavTileBakeFocus);
#[cfg(feature = "3d")]
record!(
    TiledNavMeshBakeSettings,
    max_concurrent_bakes,
    max_dispatches_per_frame,
    deterministic,
    obstacle_change_epsilon
);
#[cfg(feature = "3d")]
record!(
    OffMeshLink3d,
    start,
    end,
    bidirectional,
    cost_multiplier,
    area,
    tag
);
#[cfg(feature = "2d")]
record!(
    OffMeshLink2d,
    start,
    end,
    bidirectional,
    cost_multiplier,
    max_snap_distance,
    area,
    tag
);

impl Wire for hodox::filter::NavAreaId {
    fn write(&self, w: &mut Writer) -> Result<()> {
        w.put(&(self.index() as u8))
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        Self::new(r.get()?).ok_or(Invalid)
    }
}
record!(hodox::SurfaceCrossing, edge, seam, interval);
record!(
    hodox::CorridorVisitState,
    surface,
    area,
    rate,
    product,
    dependency,
    entry
);
record!(hodox::CorridorState, visits, goal);
impl Wire for hodox::CorridorEntry {
    fn write(&self, w: &mut Writer) -> Result<()> {
        match self {
            Self::Start(p) => w.put(&(0u8, *p)),
            Self::Portal(c) => w.put(&(1u8, *c)),
            Self::Link {
                crossing,
                rate,
                world,
            } => {
                w.put(&2u8)?;
                w.put(crossing)?;
                w.put(rate)?;
                w.put(world)
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Start(r.get()?)),
            1 => Ok(Self::Portal(r.get()?)),
            2 => Ok(Self::Link {
                crossing: r.get()?,
                rate: r.get()?,
                world: r.get()?,
            }),
            _ => Err(Invalid),
        }
    }
}

// Mirror the logical wire record. Crossing IDs here are Hodox world-local keys,
// independent of the process-global handles used by host path markers.
pub(crate) fn digest_corridor(
    d: &mut nara_input::replay::CanonicalDigest,
    state: &hodox::CorridorState,
) -> crate::rollback::DigestResult {
    let point = |d: &mut nara_input::replay::CanonicalDigest, p: hodox::verim::DVec3| {
        crate::rollback::dvec3(d, glam::DVec3::from_array(p.to_array()))
    };
    d.push_u64(state.visits.len() as u64);
    for visit in &state.visits {
        crate::rollback::surface_key(d, visit.surface)?;
        d.push_u8(visit.area.index() as u8);
        d.push_f64(visit.rate)?;
        d.push_bytes(&visit.product);
        d.push_bool(visit.dependency.is_some());
        if let Some(hash) = visit.dependency {
            d.push_bytes(&hash);
        }
        match visit.entry {
            hodox::CorridorEntry::Start(p) => {
                d.push_u8(0);
                point(d, p)?;
            }
            hodox::CorridorEntry::Portal(c) => {
                d.push_u8(1);
                d.push_u8(c.edge);
                d.push_bool(c.seam.is_some());
                if let Some((id, border)) = c.seam {
                    d.push_u64(id.0);
                    d.push_u64(border);
                }
                for t in c.interval {
                    d.push_f64(t)?;
                }
            }
            hodox::CorridorEntry::Link {
                crossing,
                rate,
                world,
            } => {
                d.push_u8(2);
                d.push_u64(crossing.link.0);
                d.push_bool(crossing.reverse);
                crate::rollback::surface_key(d, crossing.from)?;
                crate::rollback::surface_key(d, crossing.to)?;
                d.push_f64(rate)?;
                for p in world {
                    point(d, p)?;
                }
            }
        }
    }
    point(d, state.goal)
}
