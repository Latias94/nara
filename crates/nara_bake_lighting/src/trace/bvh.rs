use crate::BakeError;
use nara_core::{Vec2, Vec3};
use nara_render_data::RenderLayers;

use super::Tracer;

#[derive(Clone, Copy)]
pub(super) struct Ray {
    pub(super) origin: Vec3,
    pub(super) direction: Vec3,
    pub(super) limit: f32,
}

#[derive(Clone, Copy)]
pub(super) struct Bounds {
    pub(super) min: Vec3,
    pub(super) max: Vec3,
}

impl Bounds {
    fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    fn intersects(self, ray: Ray) -> bool {
        let (mut near, mut far) = (0.0_f32, ray.limit);
        for axis in 0..3 {
            let (position, direction) = (ray.origin[axis], ray.direction[axis]);
            if direction == 0.0 {
                if position < self.min[axis] || position > self.max[axis] {
                    return false;
                }
            } else {
                let a = (self.min[axis] - position) / direction;
                let b = (self.max[axis] - position) / direction;
                near = near.max(a.min(b));
                far = far.min(a.max(b));
                if near > far {
                    return false;
                }
            }
        }
        true
    }
}

pub(crate) const BVH_BYTES_PER_FACE: usize = 2 * size_of::<Node>() + size_of::<usize>();
pub(super) struct Node {
    bounds: Bounds,
    content: NodeContent,
}
enum NodeContent {
    Leaf(std::ops::Range<usize>),
    Branch(Box<[Node; 2]>),
}

impl Node {
    pub(super) fn build(
        bounds_for: &impl Fn(usize) -> Bounds,
        order: &mut [usize],
        start: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, BakeError> {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        let Some(&first) = order.first() else {
            return Ok(None);
        };
        let mut bounds = bounds_for(first);
        for (i, &index) in order.iter().enumerate() {
            if i % 1024 == 0 && stop() {
                return Err(BakeError::Interrupted);
            }
            bounds = bounds.union(bounds_for(index));
        }
        let content = if order.len() <= 6 {
            NodeContent::Leaf(start..start + order.len())
        } else {
            let span = bounds.max - bounds.min;
            let axis = if span.x >= span.y && span.x >= span.z {
                0
            } else if span.y >= span.z {
                1
            } else {
                2
            };
            let center = |i| {
                let b = bounds_for(i);
                b.min[axis] * 0.5 + b.max[axis] * 0.5
            };
            let median = order.len() / 2;
            order.select_nth_unstable_by(median, |&a, &b| {
                center(a).total_cmp(&center(b)).then(a.cmp(&b))
            });
            let (left, right) = order.split_at_mut(median);
            NodeContent::Branch(Box::new([
                Self::build(bounds_for, left, start, stop)?.unwrap(),
                Self::build(bounds_for, right, start + median, stop)?.unwrap(),
            ]))
        };
        Ok(Some(Self { bounds, content }))
    }
    pub(super) fn candidates(
        &self,
        point: Vec3,
        order: &[usize],
        out: &mut std::collections::BTreeSet<usize>,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), BakeError> {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        if point.cmplt(self.bounds.min).any() || point.cmpgt(self.bounds.max).any() {
            return Ok(());
        }
        match &self.content {
            NodeContent::Leaf(range) => out.extend(&order[range.clone()]),
            NodeContent::Branch(children) => {
                for child in children.iter() {
                    child.candidates(point, order, out, stop)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn hit(
        &self,
        tracer: &Tracer,
        ray: &mut Ray,
        shadow: bool,
        layers: RenderLayers,
    ) -> Option<(usize, Vec2, bool)> {
        if !self.bounds.intersects(*ray) {
            return None;
        }
        match &self.content {
            NodeContent::Leaf(range) => {
                let mut best = None;
                for &index in &tracer.order[range.clone()] {
                    let triangle = &tracer.triangles[index];
                    if !layers.intersects(triangle.layers) || shadow && !triangle.casts_shadows {
                        continue;
                    }
                    if let Some((distance, bary, front_face)) = triangle.hit(*ray)
                        && triangle.ray_is_blocked(bary)
                    {
                        if shadow {
                            return Some((index, bary, front_face));
                        }
                        ray.limit = distance;
                        best = Some((index, bary, front_face));
                    }
                }
                best
            }
            NodeContent::Branch(children) => {
                let left = children[0].hit(tracer, ray, shadow, layers);
                if shadow && left.is_some() {
                    return left;
                }
                children[1].hit(tracer, ray, shadow, layers).or(left)
            }
        }
    }
}
