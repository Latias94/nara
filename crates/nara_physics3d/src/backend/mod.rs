#[cfg(feature = "baryx")]
pub(crate) mod baryx;
#[cfg(feature = "rapier")]
pub(crate) mod rapier;

use nara_physics::PhysicsBackend;

use crate::{CharacterConfig3d, Collider3d, PhysicsError3d, PhysicsPose3d};

/// Returns the default compiled 3D physics backend (`Rapier` when enabled, otherwise `Baryx`).
pub(crate) const fn default_compiled_backend() -> PhysicsBackend {
    #[cfg(feature = "rapier")]
    {
        PhysicsBackend::Rapier
    }
    #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
    {
        PhysicsBackend::Baryx
    }
}

/// Static-dispatch backend container for [`crate::PhysicsWorld3d`].
///
/// In single-backend builds this enum has a single variant and zero tag overhead.
#[allow(clippy::large_enum_variant)]
pub(crate) enum WorldInner3d {
    #[cfg(feature = "rapier")]
    Rapier(rapier::RapierWorld3d),
    #[cfg(feature = "baryx")]
    Baryx(baryx::BaryxWorld3d),
}

impl Default for WorldInner3d {
    fn default() -> Self {
        Self::new(default_compiled_backend())
    }
}

impl WorldInner3d {
    pub(crate) fn try_new(backend: PhysicsBackend) -> Result<Self, PhysicsError3d> {
        match backend {
            #[cfg(feature = "rapier")]
            PhysicsBackend::Rapier => Ok(Self::Rapier(rapier::RapierWorld3d::default())),
            #[cfg(not(feature = "rapier"))]
            PhysicsBackend::Rapier => Err(PhysicsError3d::BackendUnavailable(backend)),
            #[cfg(feature = "baryx")]
            PhysicsBackend::Baryx => Ok(Self::Baryx(baryx::BaryxWorld3d::default())),
            #[cfg(not(feature = "baryx"))]
            PhysicsBackend::Baryx => Err(PhysicsError3d::BackendUnavailable(backend)),
        }
    }

    pub(crate) fn new(backend: PhysicsBackend) -> Self {
        Self::try_new(backend).unwrap_or_else(|error| panic!("{error}"))
    }

    pub(crate) fn backend(&self) -> PhysicsBackend {
        match self {
            #[cfg(feature = "rapier")]
            Self::Rapier(_) => PhysicsBackend::Rapier,
            #[cfg(feature = "baryx")]
            Self::Baryx(_) => PhysicsBackend::Baryx,
        }
    }
}

/// Single-backend builds validate eagerly. With both engines enabled, only
/// materialize the secondary representation on the first Baryx query.
#[derive(Clone, Debug)]
pub(crate) struct BackendPair<R, B> {
    #[cfg(feature = "rapier")]
    pub(crate) rapier: R,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    baryx: std::sync::Arc<std::sync::OnceLock<Result<B, PhysicsError3d>>>,
    #[cfg(not(feature = "rapier"))]
    pub(crate) baryx: B,
    marker: std::marker::PhantomData<(R, B)>,
}
impl<R, B> BackendPair<R, B> {
    pub(crate) fn new(
        #[cfg(feature = "rapier")] rapier: R,
        #[cfg(not(feature = "rapier"))] baryx: B,
    ) -> Self {
        Self {
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(not(feature = "rapier"))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: Default::default(),
            marker: std::marker::PhantomData,
        }
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn baryx(
        &self,
        init: impl FnOnce() -> Result<B, PhysicsError3d>,
    ) -> Result<&B, PhysicsError3d> {
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(init)
                .as_ref()
                .map_err(|&error| error)
        }
        #[cfg(not(feature = "rapier"))]
        {
            let _ = init;
            Ok(&self.baryx)
        }
    }
}

#[cfg(feature = "rapier")]
type RapierShape = rapier3d::prelude::SharedShape;
#[cfg(not(feature = "rapier"))]
type RapierShape = ();
#[cfg(feature = "rapier")]
type RapierController = crate::character::RapierCharacter3d;
#[cfg(not(feature = "rapier"))]
type RapierController = ();
#[cfg(feature = "baryx")]
use baryx::{BaryxCharacter3d, BaryxCompound3d, BaryxShape3d};
#[cfg(not(feature = "baryx"))]
type BaryxShape3d = ();
#[cfg(not(feature = "baryx"))]
type BaryxCompound3d = ();
#[cfg(not(feature = "baryx"))]
type BaryxCharacter3d = ();
#[cfg(feature = "baryx")]
type StaticParts = Vec<(baryx_3d::Transform3, baryx_3d::Shape3d)>;
#[cfg(not(feature = "baryx"))]
type StaticParts = ();
pub(crate) type StaticShapePair = BackendPair<RapierShape, StaticParts>;

#[derive(Clone, Debug)]
pub(crate) struct PreparedShape3dInner {
    #[cfg(feature = "baryx")]
    pub(crate) source: Collider3d,
    pub(crate) pair: BackendPair<RapierShape, BaryxShape3d>,
}
impl PreparedShape3dInner {
    pub(crate) fn new(shape: &Collider3d) -> Result<Self, PhysicsError3d> {
        Ok(Self {
            #[cfg(feature = "baryx")]
            source: shape.clone(),
            pair: BackendPair::new(
                #[cfg(feature = "rapier")]
                shape.native_shape()?,
                #[cfg(not(feature = "rapier"))]
                BaryxShape3d::from_collider(shape)?,
            ),
        })
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_shape(&self) -> Result<&BaryxShape3d, PhysicsError3d> {
        self.pair
            .baryx(|| BaryxShape3d::from_collider(&self.source))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompoundCollider3dInner(pub(crate) BackendPair<RapierShape, BaryxCompound3d>);
impl CompoundCollider3dInner {
    pub(crate) fn new(parts: &[(PhysicsPose3d, Collider3d)]) -> Result<Self, PhysicsError3d> {
        Ok(Self(BackendPair::new(
            #[cfg(feature = "rapier")]
            crate::collider::build_rapier_compound(parts)?,
            #[cfg(not(feature = "rapier"))]
            BaryxCompound3d::from_parts(parts)?,
        )))
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_compound(
        &self,
        parts: &[(PhysicsPose3d, Collider3d)],
    ) -> Result<&BaryxCompound3d, PhysicsError3d> {
        self.0.baryx(|| BaryxCompound3d::from_parts(parts))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CharacterController3dInner(
    pub(crate) BackendPair<RapierController, BaryxCharacter3d>,
);
impl CharacterController3dInner {
    pub(crate) fn new(
        shape: &Collider3d,
        config: CharacterConfig3d,
        up: nara_core::Vec3,
    ) -> Result<Self, PhysicsError3d> {
        Ok(Self(BackendPair::new(
            #[cfg(feature = "rapier")]
            RapierController::new(shape, config, up)?,
            #[cfg(not(feature = "rapier"))]
            BaryxCharacter3d::new(shape, config, up)?,
        )))
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_controller(
        &self,
        shape: &Collider3d,
        config: CharacterConfig3d,
        up: nara_core::Vec3,
    ) -> Result<&BaryxCharacter3d, PhysicsError3d> {
        self.0.baryx(|| BaryxCharacter3d::new(shape, config, up))
    }
}
