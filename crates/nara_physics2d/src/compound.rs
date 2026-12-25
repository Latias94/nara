use std::sync::{Arc, OnceLock};

use nara_core::Vec2;
use nara_ecs::Component;
use nara_scene::spatial::Transform;
#[cfg(feature = "rapier")]
use rapier2d::{math::Pose, prelude::SharedShape};

use crate::{Collider2d, PhysicsError2d, PhysicsPose2d, backend::CompoundCollider2dInner};
#[cfg(feature = "rapier")]
use crate::{native_vector, validate_local_shape, validate_shape_pose};

/// One axis-aligned box in a compound collider's local space, in scene units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompoundBox2d {
    pub center: Vec2,
    pub half_extents: Vec2,
}

/// A primitive in its collider's local frame. Compounds cannot be nested.
#[derive(Clone, Debug, PartialEq)]
pub struct CompoundPart2d {
    pub pose: PhysicsPose2d,
    pub shape: Collider2d,
}

impl From<CompoundBox2d> for CompoundPart2d {
    fn from(value: CompoundBox2d) -> Self {
        Self {
            pose: PhysicsPose2d::new(value.center, 0.0),
            shape: Collider2d::Box {
                half_extents: value.half_extents,
            },
        }
    }
}

/// Local shapes attached as a single collider, with one material and collision group.
///
/// Parts follow the entity's translation and rotation using the same rules as [`Collider2d`].
/// A compound made entirely of lines requires a static or kinematic body.
#[derive(Component, Clone, Debug)]
#[require(Transform)]
#[component(summary_tick)]
pub struct CompoundCollider2d {
    boxes: Arc<[CompoundBox2d]>,
    // Tilemap chunks only need the compact box slice until a caller requests parts.
    parts: OnceLock<Arc<[CompoundPart2d]>>,
    pub(crate) massless: bool,
    pub(crate) inner: CompoundCollider2dInner,
}

impl CompoundCollider2d {
    /// Validates nonempty local geometry and builds its reusable collision shape.
    pub fn new(boxes: impl Into<Arc<[CompoundBox2d]>>) -> Result<Self, PhysicsError2d> {
        let boxes = boxes.into();
        if boxes.is_empty() || u32::try_from(boxes.len()).is_err() {
            return Err(PhysicsError2d::InvalidCollider);
        }
        #[cfg(feature = "rapier")]
        let rapier = {
            let mut native = Vec::with_capacity(boxes.len());
            for part in boxes.iter() {
                let shape = Collider2d::Box {
                    half_extents: part.half_extents,
                }
                .native_shape()?;
                let pose = Pose::from_translation(native_vector(part.center));
                validate_shape_pose(&shape, &pose)?;
                native.push((pose, shape));
            }
            let shape = SharedShape::compound(native);
            validate_local_shape(&shape)?;
            shape
        };
        #[cfg(not(feature = "rapier"))]
        let derived_parts: Vec<CompoundPart2d> =
            boxes.iter().copied().map(CompoundPart2d::from).collect();
        #[cfg(feature = "rapier")]
        let derived_parts: &[CompoundPart2d] = &[];
        let inner = CompoundCollider2dInner::from_parts(
            #[cfg(not(feature = "rapier"))]
            &derived_parts,
            #[cfg(feature = "rapier")]
            derived_parts,
            #[cfg(feature = "rapier")]
            rapier,
        )?;
        Ok(Self {
            boxes,
            parts: OnceLock::new(),
            massless: false,
            inner,
        })
    }

    /// Builds a collider from local poses and primitives, preserving their input order.
    pub fn from_parts(parts: impl Into<Arc<[CompoundPart2d]>>) -> Result<Self, PhysicsError2d> {
        let parts = parts.into();
        if parts.is_empty() || u32::try_from(parts.len()).is_err() {
            return Err(PhysicsError2d::InvalidCollider);
        }
        let boxes = parts
            .iter()
            .map(|part| match part.shape {
                Collider2d::Box { half_extents } if part.pose.rotation == 0.0 => {
                    Some(CompoundBox2d {
                        center: part.pose.translation,
                        half_extents,
                    })
                }
                _ => None,
            })
            .collect::<Option<Arc<[_]>>>()
            .unwrap_or_default();
        let mut massless = true;
        for part in parts.iter() {
            part.pose.validate()?;
            massless &= part.shape.is_line();
        }
        #[cfg(feature = "rapier")]
        let rapier = {
            let mut native = Vec::with_capacity(parts.len());
            for part in parts.iter() {
                let pose = part.pose.native()?;
                let shape = part.shape.native_shape()?;
                validate_shape_pose(&shape, &pose)?;
                // Parry treats polylines as composites and forbids nested composites.
                if let Some(line) = shape.as_polyline() {
                    for segment in line.segments() {
                        let edge = SharedShape::new(segment);
                        validate_shape_pose(&edge, &pose)?;
                        native.push((pose, edge));
                    }
                } else {
                    native.push((pose, shape));
                }
            }
            if u32::try_from(native.len()).is_err() {
                return Err(PhysicsError2d::InvalidCollider);
            }
            let shape = SharedShape::compound(native);
            if massless {
                validate_shape_pose(&shape, &Pose::IDENTITY)?;
            } else {
                validate_local_shape(&shape)?;
            }
            shape
        };
        let inner = CompoundCollider2dInner::from_parts(
            &parts,
            #[cfg(feature = "rapier")]
            rapier,
        )?;
        Ok(Self {
            parts: OnceLock::from(parts),
            boxes,
            massless,
            inner,
        })
    }

    /// Borrows the authored parts, including each polyline as a single part.
    #[must_use]
    pub fn parts(&self) -> &[CompoundPart2d] {
        self.parts.get_or_init(|| {
            self.boxes
                .iter()
                .copied()
                .map(CompoundPart2d::from)
                .collect()
        })
    }

    /// All local boxes in construction order, or an empty slice if any part is not
    /// an unrotated box. Use [`Self::parts`] for general geometry.
    #[must_use]
    pub fn boxes(&self) -> &[CompoundBox2d] {
        &self.boxes
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn validate_world_edges(&self, world: &Pose) -> Result<(), PhysicsError2d> {
        if !self.boxes.is_empty() {
            return Ok(());
        }
        let compound = self
            .inner
            .rapier
            .as_compound()
            .expect("constructed compound");
        for (local, part) in compound.shapes() {
            if part.as_segment().is_some() {
                validate_shape_pose(part, &(*world * *local))?;
            }
        }
        Ok(())
    }
}

impl PartialEq for CompoundCollider2d {
    fn eq(&self, other: &Self) -> bool {
        if !self.boxes.is_empty() || !other.boxes.is_empty() {
            return Arc::ptr_eq(&self.boxes, &other.boxes) || self.boxes == other.boxes;
        }
        let (a, b) = (self.parts(), other.parts());
        std::ptr::eq(a, b) || a == b
    }
}

/// A rectangle of grid cells starting at `(x, y)` and extending in the positive directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Covers solid cells with nonoverlapping rectangles in row-major order.
///
/// At each uncovered solid cell, extends the rectangle across the row and then across matching
/// rows. This keeps contiguous horizontal tile surfaces in one box. The predicate runs once per
/// cell in row-major order. Call separately for tile subsets with different collision layers.
#[must_use]
pub fn merge_solid_grid_rects(
    width: u32,
    height: u32,
    mut is_solid: impl FnMut(u32, u32) -> bool,
) -> Vec<GridRect> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let stride = width as usize;
    let mut cells = Vec::new();
    for y in 0..height {
        cells.extend((0..width).map(|x| is_solid(x, y)));
    }

    let mut rectangles = Vec::new();
    for y in 0..height as usize {
        for x in 0..stride {
            let start = y * stride + x;
            if !cells[start] {
                continue;
            }
            let run = cells[start..(y + 1) * stride]
                .iter()
                .take_while(|&&solid| solid)
                .count();
            let mut end = y + 1;
            while end < height as usize
                && cells[end * stride + x..end * stride + x + run]
                    .iter()
                    .all(|&solid| solid)
            {
                end += 1;
            }
            for row in y..end {
                let start = row * stride + x;
                cells[start..start + run].fill(false);
            }
            rectangles.push(GridRect {
                x: x as u32,
                y: y as u32,
                width: run as u32,
                height: (end - y) as u32,
            });
        }
    }
    rectangles
}
