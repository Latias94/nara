//! Optional baked visibility. Rooms and ordered, convex portal corners use absolute world coordinates.
//! ECS capture subtracts the current floating origin once, before traversal.
use nara_core::{Aabb3d, Mat4, Vec2, Vec3};
use nara_ecs::{Component, Resource};
use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, Schema};
use std::collections::{BTreeMap, HashMap};

/// Also serves as an explicit membership tag on a draw entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Component, Schema)]
#[schema(id = "nara.PortalRoomId", version = 1, transparent)]
pub struct PortalRoomId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct PortalRoom3d {
    pub id: PortalRoomId,
    pub bounds: Aabb3d,
}
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct PortalLink3d {
    pub from: PortalRoomId,
    pub to: PortalRoomId,
    pub corners: [Vec3; 4],
    pub open: bool,
    pub two_way: bool,
}

// Fixed-length arrays are not schema leaves. Use named fields for the four corners
// so malformed sequences cannot enter the graph, including via cooked scenes.
#[derive(Schema)]
#[schema(id = "nara.PortalRoom3d", version = 1, group = "Rendering")]
struct RoomRecord {
    id: u32,
    bounds: Aabb3d,
}
#[derive(Schema)]
#[schema(id = "nara.PortalLink3d", version = 1, group = "Rendering")]
struct LinkRecord {
    from: u32,
    to: u32,
    a: Vec3,
    b: Vec3,
    c: Vec3,
    d: Vec3,
    open: bool,
    two_way: bool,
}
impl PortalRoom3d {
    fn record(&self) -> RoomRecord {
        RoomRecord {
            id: self.id.0,
            bounds: self.bounds,
        }
    }
    fn from_record(row: RoomRecord) -> Self {
        Self {
            id: PortalRoomId(row.id),
            bounds: row.bounds,
        }
    }
}
impl PortalLink3d {
    fn record(&self) -> LinkRecord {
        let [a, b, c, d] = self.corners;
        LinkRecord {
            from: self.from.0,
            to: self.to.0,
            a,
            b,
            c,
            d,
            open: self.open,
            two_way: self.two_way,
        }
    }
    fn from_record(row: LinkRecord) -> Self {
        Self {
            from: PortalRoomId(row.from),
            to: PortalRoomId(row.to),
            corners: [row.a, row.b, row.c, row.d],
            open: row.open,
            two_way: row.two_way,
        }
    }
}
macro_rules! record_codec {
    ($component:ty, $record:ty) => {
        impl Schema for $component {
            const COMPONENT_ID: &'static str = <$record>::COMPONENT_ID;

            fn type_schema() -> Result<nara_reflect::TypeSchema, ComponentCodecError> {
                <$record>::type_schema()
            }
            fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
                <$record>::decode_component(value).map(Self::from_record)
            }
            fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
                self.record().encode_component()
            }
            nara_reflect::__schema_postcard_methods! {
                fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
                    self.record().encode_postcard()
                }
                fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
                    <$record>::decode_postcard(bytes).map(Self::from_record)
                }
                fn visit_postcard_references(
                    &self, _: &mut dyn FnMut(nara_reflect::PostcardReference),
                ) -> Result<(), ComponentCodecError> {
                    Ok(())
                }
            }
        }
    };
}
record_codec!(PortalRoom3d, RoomRecord);
record_codec!(PortalLink3d, LinkRecord);

macro_rules! portal_components {
    ($visit:ident) => {
        $visit!(PortalRoomId, PortalRoom3d, PortalLink3d)
    };
}

/// Optional baked portal schemas paired with runtime portal registration.
pub fn portal_visibility_3d_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, ComponentCodecError> {
    macro_rules! schemas {
        ($($component:ty),*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    portal_components!(schemas)
}

/// Registers the three optional baked scene components outside the built-in catalog.
#[cfg(feature = "runtime")]
pub fn register_visibility_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;
    if !crate::has_visibility_registry(app) {
        return Err(Box::new(nara_scene::SceneError::from(
            nara_reflect::SchemaRegistrationError::MissingRegistry,
        )));
    }
    macro_rules! register {
        ($($component:ty),*) => {{ $(register_builtin_scene_component::<$component>(app)?;)* }};
    }
    portal_components!(register);
    Ok(())
}

/// Enables room extraction. Mark each participating renderer camera with
/// [`PortalVisibilityCamera3d`] so auxiliary views never inherit the main PVS.
#[derive(Default, Resource)]
pub struct PortalVisibilityConfig;

#[derive(Default, Component)]
pub struct PortalVisibilityCamera3d;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PortalScissorRect {
    pub min: Vec2,
    pub max: Vec2,
}
impl PortalScissorRect {
    pub const FULL: Self = Self {
        min: Vec2::NEG_ONE,
        max: Vec2::ONE,
    };
    fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct PortalVisibilityResult {
    pub visible_rooms: BTreeMap<PortalRoomId, PortalScissorRect>,
}
impl PortalVisibilityResult {
    pub fn is_aabb_visible(&self, room: PortalRoomId, aabb: &Aabb3d, view_proj: Mat4) -> bool {
        let Some(rect) = self.visible_rooms.get(&room) else {
            return false;
        };
        rect.overlaps(aabb, view_proj)
    }
}
impl PortalScissorRect {
    fn overlaps(self, aabb: &Aabb3d, view_proj: Mat4) -> bool {
        // Homogeneous support tests also work for boxes crossing the eye plane.
        let mut outside = 0x3f;
        for p in corners(*aabb) {
            let q = view_proj.as_dmat4() * p.as_dvec3().extend(1.0);
            if !q.is_finite() {
                return true;
            }
            let mut mask = 0;
            for (i, d) in distances(q.to_array(), self).into_iter().enumerate() {
                if d < -1e-6 * q.w.abs().max(1.0) {
                    mask |= 1 << i;
                }
            }
            outside &= mask;
            if outside == 0 {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid portal quad at link {0}")]
pub struct InvalidPortal(pub usize);

#[derive(Debug)]
struct Edge {
    to: PortalRoomId,
    // A malformed open link carries its entire parent scissor.
    quad: Option<[Vec3; 4]>,
}
fn valid_quad(quad: [Vec3; 4]) -> bool {
    let [a, b, c, d] = quad.map(|p| p.as_dvec3());
    let Some(normal) = (b - a).cross(c - a).try_normalize() else {
        return false;
    };
    (d - a).dot(normal).abs() <= 1e-5 * (d - a).length()
        && [(a, b, c), (b, c, d), (c, d, a), (d, a, b)]
            .into_iter()
            .all(|(x, y, z)| {
                let turn = (y - x).cross(z - y).dot(normal);
                turn.is_finite() && turn > 0.
            })
}

#[derive(Default, Debug)]
pub struct PortalVisibilityGraph {
    rooms: BTreeMap<PortalRoomId, Aabb3d>,
    links: BTreeMap<PortalRoomId, Vec<Edge>>,
}
impl PortalVisibilityGraph {
    /// Strict bake-time validation, including doors that may open later.
    pub fn try_new(rooms: &[PortalRoom3d], links: &[PortalLink3d]) -> Result<Self, InvalidPortal> {
        if let Some(index) = links.iter().position(|link| !valid_quad(link.corners)) {
            return Err(InvalidPortal(index));
        }
        Ok(Self::new(rooms, links))
    }
    /// Runtime construction keeps malformed open links traversable.
    pub fn new(rooms: &[PortalRoom3d], links: &[PortalLink3d]) -> Self {
        let mut graph = Self::default();
        for room in rooms {
            graph
                .rooms
                .entry(room.id)
                .and_modify(|b| *b = b.union(room.bounds))
                .or_insert(room.bounds);
        }
        for link in links {
            if !link.open
                || !graph.rooms.contains_key(&link.from)
                || !graph.rooms.contains_key(&link.to)
            {
                continue;
            }
            let quad = valid_quad(link.corners).then_some(link.corners);
            graph
                .links
                .entry(link.from)
                .or_default()
                .push(Edge { to: link.to, quad });
            if link.two_way {
                graph.links.entry(link.to).or_default().push(Edge {
                    to: link.from,
                    quad,
                });
            }
        }
        graph
    }
    pub fn contains(&self, id: PortalRoomId) -> bool {
        self.rooms.contains_key(&id)
    }
    pub fn traverse(&self, eye: Vec3, view_proj: Mat4) -> PortalVisibilityResult {
        let mut scratch = PortalScratch::default();
        self.traverse_into(eye, view_proj, &mut scratch);
        PortalVisibilityResult {
            visible_rooms: scratch.visible.into_iter().collect(),
        }
    }
    pub(crate) fn traverse_into(&self, eye: Vec3, view_proj: Mat4, scratch: &mut PortalScratch) {
        scratch.visible.clear();
        scratch.stack.clear();
        let mut walk = Traversal {
            graph: self,
            eye,
            view_proj,
            scratch,
            remaining: 65536,
        };
        // An orthographic near rectangle may span disconnected rooms.
        if view_proj.is_finite()
            && view_proj.row(3).truncate().length_squared() > 1e-12
            && view_proj.as_dmat4().determinant() != 0.0
        {
            for (&id, room) in &self.rooms {
                if room.contains(eye) && !walk.visit(id, PortalScissorRect::FULL) {
                    break;
                }
            }
        }
        if walk.scratch.visible.is_empty() || walk.remaining == 0 {
            scratch
                .visible
                .extend(self.rooms.keys().map(|&id| (id, PortalScissorRect::FULL)));
        }
    }
    pub(crate) fn classify(
        &self,
        scratch: &PortalScratch,
        id: PortalRoomId,
        bounds: &Aabb3d,
        clip: Mat4,
    ) -> RoomVisibility {
        if scratch
            .visible
            .get(&id)
            .is_some_and(|rect| rect.overlaps(bounds, clip))
        {
            return RoomVisibility::Visible;
        }
        let Some(room) = self.rooms.get(&id) else {
            return RoomVisibility::Uncertain;
        };
        if !room.contains(bounds.min())
            || !room.contains(bounds.max())
            || scratch.visible.keys().any(|other| {
                let b = self.rooms[other];
                *other != id
                    && b.min().cmple(bounds.max()).all()
                    && bounds.min().cmple(b.max()).all()
            })
        {
            RoomVisibility::Uncertain
        } else {
            RoomVisibility::Hidden
        }
    }
}
/// An ambiguous tag can neither suppress a draw nor establish opaque coverage.
#[derive(PartialEq, Eq)]
pub(crate) enum RoomVisibility {
    Visible,
    Hidden,
    Uncertain,
}
#[derive(Default)]
pub(crate) struct PortalScratch {
    visible: HashMap<PortalRoomId, PortalScissorRect>,
    stack: Vec<PortalRoomId>,
}
struct Traversal<'a> {
    graph: &'a PortalVisibilityGraph,
    eye: Vec3,
    view_proj: Mat4,
    scratch: &'a mut PortalScratch,
    remaining: usize,
}
impl Traversal<'_> {
    fn visit(&mut self, id: PortalRoomId, rect: PortalScissorRect) -> bool {
        if self.scratch.stack.len() >= 64 || self.remaining == 0 {
            self.remaining = 0;
            return false;
        }
        self.remaining -= 1;
        self.scratch
            .visible
            .entry(id)
            .and_modify(|r| *r = r.union(rect))
            .or_insert(rect);
        self.scratch.stack.push(id);
        // Propagate each path separately. A union can include gaps between doors.
        if let Some(edges) = self.graph.links.get(&id) {
            for &Edge { to: next, quad } in edges {
                if !self.scratch.stack.contains(&next)
                    && let Some(child) = portal_clip(quad, self.eye, self.view_proj, rect)
                    && !self.visit(next, child)
                {
                    return false;
                }
            }
        }
        self.scratch.stack.pop();
        true
    }
}

fn portal_clip(
    quad: Option<[Vec3; 4]>,
    eye: Vec3,
    clip: Mat4,
    parent: PortalScissorRect,
) -> Option<PortalScissorRect> {
    let Some(quad) = quad else {
        return Some(parent);
    };
    let [a, b, c, _] = quad.map(|p| p.as_dvec3());
    let normal = (b - a).cross(c - a).normalize();
    let points = quad.map(|p| project(clip, p));
    // A doorway is an aperture, not opaque geometry. Any edge crossing
    // from behind the eye through the near slab can admit valid rays.
    if (eye.as_dvec3() - a).dot(normal).abs() <= 1e-5
        || (points.iter().any(|p| p[3] > 0.) && points.iter().any(|p| p[2] >= p[3] || p[3] <= 0.))
    {
        return Some(parent);
    }
    let polygon = Polygon::clip_planes(&points, parent, 5)?;
    let mut lo = parent.max;
    let mut hi = parent.min;
    for &[x, y, _, w] in polygon.points() {
        if w <= 0.0 {
            return Some(parent);
        }
        let p = Vec2::new((x / w) as f32, (y / w) as f32);
        lo = lo.min(p);
        hi = hi.max(p);
    }
    lo.cmplt(hi).all().then_some(PortalScissorRect {
        min: lo.max(parent.min),
        max: hi.min(parent.max),
    })
}

pub(crate) fn corners(bounds: Aabb3d) -> [Vec3; 8] {
    let (a, b) = (bounds.min(), bounds.max());
    std::array::from_fn(|i| {
        Vec3::new(
            if i & 1 == 0 { a.x } else { b.x },
            if i & 2 == 0 { a.y } else { b.y },
            if i & 4 == 0 { a.z } else { b.z },
        )
    })
}
pub(crate) fn project(clip: Mat4, p: Vec3) -> [f64; 4] {
    (clip.as_dmat4() * p.as_dvec3().extend(1.0)).to_array()
}
fn distances([x, y, z, w]: [f64; 4], rect: PortalScissorRect) -> [f64; 6] {
    [
        x - f64::from(rect.min.x) * w,
        f64::from(rect.max.x) * w - x,
        y - f64::from(rect.min.y) * w,
        f64::from(rect.max.y) * w - y,
        z,
        w - z,
    ]
}
// Sutherland-Hodgman in homogeneous coordinates. A convex quad gains at most one
// vertex per plane. The fixed storage is shared by portals and depth rasterization.
#[derive(Default)]
pub(crate) struct Polygon {
    data: [[f64; 4]; 12],
    len: usize,
}
impl Polygon {
    pub(crate) fn points(&self) -> &[[f64; 4]] {
        &self.data[..self.len]
    }
    fn push(&mut self, p: [f64; 4]) -> Option<()> {
        *self.data.get_mut(self.len)? = p;
        self.len += 1;
        Some(())
    }
    pub(crate) fn clip(points: &[[f64; 4]], rect: PortalScissorRect) -> Option<Self> {
        Self::clip_planes(points, rect, 6)
    }
    fn clip_planes(points: &[[f64; 4]], rect: PortalScissorRect, planes: usize) -> Option<Self> {
        let mut input = Self::default();
        for &p in points {
            if !p.iter().all(|v| v.is_finite()) {
                return None;
            }
            input.push(p)?;
        }
        for plane in 0..planes {
            let mut output = Self::default();
            let mut a = *input.points().last()?;
            let mut da = distances(a, rect)[plane];
            for &b in input.points() {
                let db = distances(b, rect)[plane];
                if (da < 0.0) != (db < 0.0) && da != 0.0 && db != 0.0 {
                    let t = da / (da - db);
                    output.push(std::array::from_fn(|i| a[i] + t * (b[i] - a[i])))?;
                }
                if db >= 0.0 {
                    output.push(b)?;
                }
                a = b;
                da = db;
            }
            input = output;
        }
        (input.len >= 3).then_some(input)
    }
}
