//! Static-dispatch 2D physics backend seam supporting Rapier and Baryx.

#[cfg(feature = "baryx")]
pub(crate) mod baryx;
#[cfg(feature = "rapier")]
pub(crate) mod rapier;

use nara_physics::PhysicsBackend;

#[cfg(feature = "baryx")]
use crate::CompoundPart2d;
use crate::{Collider2d, PhysicsError2d};
#[cfg(feature = "baryx")]
use baryx::{BaryxCompound2d, BaryxShape2d};
#[cfg(feature = "rapier")]
use rapier2d::prelude::SharedShape;
#[cfg(all(feature = "rapier", feature = "baryx"))]
use std::sync::{Arc, OnceLock};

/// Returns the default compiled 2D physics backend (`Rapier` when enabled, otherwise `Baryx`).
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

#[allow(clippy::large_enum_variant)]
pub(crate) enum WorldInner2d {
    #[cfg(feature = "rapier")]
    Rapier(rapier::RapierWorld2d),
    #[cfg(feature = "baryx")]
    Baryx(baryx::BaryxWorld2d),
}

impl Default for WorldInner2d {
    fn default() -> Self {
        Self::try_new(default_compiled_backend())
            .expect("default compiled 2D physics backend must be available")
    }
}

impl WorldInner2d {
    #[cfg(all(test, feature = "baryx"))]
    pub(crate) fn as_baryx(&self) -> Option<&baryx::BaryxWorld2d> {
        #[cfg(feature = "rapier")]
        match self {
            Self::Baryx(world) => Some(world),
            Self::Rapier(_) => None,
        }
        #[cfg(not(feature = "rapier"))]
        {
            let Self::Baryx(world) = self;
            Some(world)
        }
    }

    pub(crate) fn try_new(backend: PhysicsBackend) -> Result<Self, PhysicsError2d> {
        match backend {
            #[cfg(feature = "rapier")]
            PhysicsBackend::Rapier => Ok(Self::Rapier(rapier::RapierWorld2d::default())),
            #[cfg(not(feature = "rapier"))]
            PhysicsBackend::Rapier => Err(PhysicsError2d::BackendUnavailable(backend)),
            #[cfg(feature = "baryx")]
            PhysicsBackend::Baryx => Ok(Self::Baryx(baryx::BaryxWorld2d::new())),
            #[cfg(not(feature = "baryx"))]
            PhysicsBackend::Baryx => Err(PhysicsError2d::BackendUnavailable(backend)),
        }
    }

    pub(crate) fn backend(&self) -> PhysicsBackend {
        match self {
            #[cfg(feature = "rapier")]
            Self::Rapier(_) => PhysicsBackend::Rapier,
            #[cfg(feature = "baryx")]
            Self::Baryx(_) => PhysicsBackend::Baryx,
        }
    }

    pub(crate) fn provenance(&self) -> nara_physics::PhysicsProvenance {
        match self {
            #[cfg(feature = "rapier")]
            Self::Rapier(_) => {
                nara_physics::PhysicsProvenance::rapier("rapier2d", rapier2d::VERSION, "dim2")
            }
            #[cfg(feature = "baryx")]
            Self::Baryx(_) => crate::BARYX_PHYSICS_PROVENANCE,
        }
    }
}

/// Prepare the default backend eagerly. Clones share the other backend's
/// conversion, including any validation error.
#[derive(Clone, Debug)]
pub(crate) struct BackendPair<S, B = ()> {
    pub(crate) source: S,
    #[cfg(feature = "rapier")]
    pub(crate) rapier: SharedShape,
    #[cfg(all(feature = "rapier", feature = "baryx"))]
    baryx: Arc<OnceLock<Result<B, PhysicsError2d>>>,
    #[cfg(not(feature = "rapier"))]
    pub(crate) baryx: B,
    #[cfg(not(feature = "baryx"))]
    marker: std::marker::PhantomData<B>,
}

impl<S, B> BackendPair<S, B> {
    pub(crate) fn from_native(
        source: S,
        #[cfg(feature = "rapier")] rapier: SharedShape,
        #[cfg(not(feature = "rapier"))] baryx: B,
    ) -> Self {
        Self {
            source,
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            baryx: Arc::default(),
            #[cfg(not(feature = "rapier"))]
            baryx,
            #[cfg(not(feature = "baryx"))]
            marker: std::marker::PhantomData,
        }
    }

    #[cfg(feature = "baryx")]
    fn baryx_or_init(
        &self,
        build: impl FnOnce() -> Result<B, PhysicsError2d>,
    ) -> Result<&B, PhysicsError2d> {
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(build)
                .as_ref()
                .map_err(|&error| error)
        }
        #[cfg(not(feature = "rapier"))]
        {
            let _ = build;
            Ok(&self.baryx)
        }
    }
}

#[cfg(feature = "baryx")]
pub(crate) type PreparedShape2dInner = BackendPair<Collider2d, BaryxShape2d>;
#[cfg(not(feature = "baryx"))]
pub(crate) type PreparedShape2dInner = BackendPair<Collider2d>;

impl PreparedShape2dInner {
    pub(crate) fn new(source: Collider2d) -> Result<Self, PhysicsError2d> {
        #[cfg(feature = "rapier")]
        let native = source.native_shape()?;
        #[cfg(not(feature = "rapier"))]
        let native = BaryxShape2d::from_collider(&source)?;
        Ok(Self::from_native(source, native))
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_shape(&self) -> Result<&BaryxShape2d, PhysicsError2d> {
        self.baryx_or_init(|| BaryxShape2d::from_collider(&self.source))
    }
}

#[cfg(feature = "baryx")]
pub(crate) type CompoundCollider2dInner = BackendPair<(), BaryxCompound2d>;
#[cfg(not(feature = "baryx"))]
pub(crate) type CompoundCollider2dInner = BackendPair<()>;

#[cfg(feature = "baryx")]
impl CompoundCollider2dInner {
    pub(crate) fn baryx_compound(
        &self,
        parts: &[CompoundPart2d],
    ) -> Result<&BaryxCompound2d, PhysicsError2d> {
        self.baryx_or_init(|| BaryxCompound2d::from_parts(parts))
    }
}

/// Backend-encapsulated top-down 2D character controller.
#[derive(Clone, Debug)]
pub(crate) struct TopDownCharacterInner {
    pub(crate) shape: PreparedShape2dInner,
    #[cfg(feature = "rapier")]
    pub(crate) controller: rapier2d::control::KinematicCharacterController,
}

impl TopDownCharacterInner {
    pub(crate) fn new(source: Collider2d, margin: f32) -> Result<Self, PhysicsError2d> {
        let shape = PreparedShape2dInner::new(source)?;
        #[cfg(feature = "rapier")]
        let controller = crate::character::top_down_controller(margin);
        #[cfg(not(feature = "rapier"))]
        let _ = margin;
        Ok(Self {
            shape,
            #[cfg(feature = "rapier")]
            controller,
        })
    }
}

/// Backend-encapsulated 2D platformer character controller.
#[derive(Clone, Debug)]
pub(crate) struct PlatformerCharacterInner {
    pub(crate) shape: PreparedShape2dInner,
}

impl PlatformerCharacterInner {
    pub(crate) fn new(source: Collider2d) -> Result<Self, PhysicsError2d> {
        let shape = PreparedShape2dInner::new(source)?;
        Ok(Self { shape })
    }
}

#[cfg(all(test, feature = "rapier", feature = "baryx"))]
#[test]
fn cloned_geometry_shares_the_lazy_backend_conversion() {
    let shape = PreparedShape2dInner::new(Collider2d::circle(1.0)).unwrap();
    let cloned = shape.clone();
    assert!(std::ptr::eq(
        shape.baryx_shape().unwrap(),
        cloned.baryx_shape().unwrap()
    ));
    let compound = crate::CompoundCollider2d::from_parts([CompoundPart2d {
        pose: crate::PhysicsPose2d::IDENTITY,
        shape: Collider2d::circle(1.0),
    }])
    .unwrap();
    let cloned = compound.clone();
    assert!(std::ptr::eq(
        compound.inner.baryx_compound(compound.parts()).unwrap(),
        cloned.inner.baryx_compound(cloned.parts()).unwrap()
    ));
}
