use crate::presented_targets::PresentedTargets;
use std::{collections::HashMap, sync::Arc};

use nara_asset_formats::{AlphaMode, model::MeshAsset};
use nara_core::{Affine3A, RenderLayerMask, Vec2};
use nara_ecs::{Entity, Resource};

use crate::{PresentedRay3d, RenderPresentationStamp, RenderTarget, RenderViewId};

/// Pick precision captured independently of the renderer's ECS component types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentedMeshPick3d {
    Bounds,
    Triangles,
}

/// Geometry, material and picking state captured for one submitted view.
pub struct PresentedMeshDraw {
    entity: Entity,
    instance: Option<(u32, u64)>,
    pickable: Option<PresentedMeshPick3d>,
    mesh: Arc<MeshAsset>,
    transform: Affine3A,
    layers: RenderLayerMask,
    alpha: AlphaMode,
    double_sided: bool,
    fade: f32,
}

impl PresentedMeshDraw {
    pub fn new(
        entity: Entity,
        mesh: Arc<MeshAsset>,
        transform: Affine3A,
        layers: impl Into<RenderLayerMask>,
        alpha: AlphaMode,
        double_sided: bool,
        fade: f32,
    ) -> Self {
        Self {
            entity,
            instance: None,
            pickable: None,
            mesh,
            transform,
            layers: layers.into(),
            alpha,
            double_sided,
            fade,
        }
    }

    /// Capture the authored ordinal and revision together, independent of draw compaction.
    #[must_use]
    pub fn with_instance(mut self, index: u32, revision: u64) -> Self {
        self.instance = Some((index, revision));
        self
    }

    pub fn instance_index(&self) -> Option<u32> {
        self.instance.map(|(index, _)| index)
    }

    pub fn instance_revision(&self) -> Option<u64> {
        self.instance.map(|(_, revision)| revision)
    }

    /// Unmarked draws still contribute to opaque depth queries.
    #[must_use]
    pub fn with_pickable(mut self, precision: Option<PresentedMeshPick3d>) -> Self {
        self.pickable = precision;
        self
    }

    pub fn pickable(&self) -> Option<PresentedMeshPick3d> {
        self.pickable
    }

    pub fn entity(&self) -> Entity {
        self.entity
    }
    pub fn mesh(&self) -> &MeshAsset {
        &self.mesh
    }
    pub fn transform(&self) -> Affine3A {
        self.transform
    }
    pub fn layers(&self) -> RenderLayerMask {
        self.layers
    }
    pub fn alpha(&self) -> AlphaMode {
        self.alpha
    }
    pub fn double_sided(&self) -> bool {
        self.double_sided
    }

    pub fn covers_pixel(&self, position: Vec2) -> bool {
        if self.fade == 0.0 {
            return true;
        }
        // Match clip_lod in the mesh shader, including its whole-pixel coordinates.
        let position = position.floor();
        let fract = |value: f32| value - value.floor();
        let noise = fract(52.982_918 * fract(position.dot(Vec2::new(0.067_110_56, 0.005_837_15))));
        (noise < self.fade.abs()) != (self.fade > 0.0)
    }
}

pub type ViewDraws = HashMap<RenderViewId, Vec<PresentedMeshDraw>>;

pub struct TargetMeshes {
    stamp: RenderPresentationStamp,
    world_origin_offset: [f64; 3],
    views: HashMap<RenderViewId, Arc<[PresentedMeshDraw]>>,
    is_live: Box<dyn Fn() -> bool + Send + Sync>,
}

impl TargetMeshes {
    /// Captures view geometry with the producer's nonblocking presentation lease check.
    pub fn new(
        stamp: RenderPresentationStamp,
        world_origin_offset: [f64; 3],
        views: ViewDraws,
        is_live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            stamp,
            world_origin_offset,
            views: views
                .into_iter()
                .map(|(id, draws)| (id, draws.into()))
                .collect(),
            is_live: Box::new(is_live),
        }
    }

    fn is_live(&self) -> bool {
        (self.is_live)()
    }
}

/// Opt-in snapshot of the meshes actually submitted and presented for each live view.
#[derive(Default, Resource)]
pub struct PresentedMeshes3d(PresentedTargets<TargetMeshes>);

impl PresentedMeshes3d {
    /// Reads the submitted geometry and its origin only when the view and stamp are current.
    pub fn with_view<T>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(&[PresentedMeshDraw], [f64; 3]) -> T,
    ) -> Option<T> {
        let (draws, origin) = self.snapshot(ray)?;
        Some(query(&draws, origin))
    }

    /// Pins just the requested view. Queries can outlive the read lock and a subsequent publish.
    pub fn snapshot(&self, ray: PresentedRay3d) -> Option<(Arc<[PresentedMeshDraw]>, [f64; 3])> {
        let target = self.0.get(ray.target)?;
        if target.stamp != ray.presentation || !target.is_live() {
            return None;
        }
        Some((
            target.views.get(&ray.view)?.clone(),
            target.world_origin_offset,
        ))
    }

    pub fn publish(&self, target: RenderTarget, capture: TargetMeshes) {
        self.0.publish(
            capture.stamp.submission_id,
            target,
            Some(capture),
            TargetMeshes::is_live,
        );
    }
    pub fn invalidate(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        self.0.invalidate(target, stamp, |entry| entry.stamp);
    }
    pub fn clear(&self) {
        self.0.clear();
    }
}

#[test]
fn lease_can_clear_during_snapshot() {
    let picks = Arc::new(PresentedMeshes3d::default());
    let target = RenderTarget::PrimaryWindow;
    let view = RenderViewId::try_acquire().unwrap();
    let presentation = RenderPresentationStamp {
        source_generation: crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 0,
        submission_id: None,
    };
    let ray = PresentedRay3d {
        view_layers: Default::default(),
        window: nara_window::WindowId::PRIMARY,
        frame_index: 0,
        presentation,
        target,
        camera: Entity::PLACEHOLDER,
        view,
        ray: nara_core::Ray3d::new(nara_core::Vec3::ZERO, nara_core::Vec3::Z).unwrap(),
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    let other = picks.clone();
    picks.publish(
        target,
        TargetMeshes::new(
            presentation,
            [0.0; 3],
            HashMap::from([(view, Vec::new())]),
            move || {
                other.clear();
                true
            },
        ),
    );
    assert!(
        picks
            .with_view(ray, |_, _| picks.snapshot(ray).is_none())
            .unwrap()
    );
}
