//! Static-dispatch 2D physics backend seam supporting Rapier and Baryx.

#[cfg(feature = "baryx")]
pub(crate) mod baryx;
#[cfg(feature = "rapier")]
pub(crate) mod rapier;

use nara_physics::PhysicsBackend;

use crate::{Collider2d, CompoundPart2d, PhysicsError2d};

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
        Self::new(default_compiled_backend())
    }
}

impl WorldInner2d {
    pub(crate) fn new(backend: PhysicsBackend) -> Self {
        match backend {
            #[cfg(feature = "rapier")]
            PhysicsBackend::Rapier => Self::Rapier(rapier::RapierWorld2d::default()),
            #[cfg(not(feature = "rapier"))]
            PhysicsBackend::Rapier => panic!(
                "PhysicsBackend::Rapier is not compiled into nara_physics2d; enable the `rapier` feature"
            ),
            #[cfg(feature = "baryx")]
            PhysicsBackend::Baryx => Self::Baryx(baryx::BaryxWorld2d::new()),
            #[cfg(not(feature = "baryx"))]
            PhysicsBackend::Baryx => panic!(
                "PhysicsBackend::Baryx is not compiled into nara_physics2d; enable the `baryx` feature"
            ),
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

    pub(crate) fn checkpoint_copy(&self) -> Self {
        match self {
            #[cfg(feature = "rapier")]
            Self::Rapier(world) => Self::Rapier(world.checkpoint_copy()),
            #[cfg(feature = "baryx")]
            Self::Baryx(world) => Self::Baryx(world.checkpoint_copy()),
        }
    }
}

/// Backend-encapsulated validated 2D shape.
#[derive(Clone, Debug)]
pub(crate) struct PreparedShape2dInner {
    pub(crate) source: Collider2d,
    #[cfg(feature = "rapier")]
    pub(crate) rapier: rapier2d::prelude::SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    pub(crate) baryx: baryx::BaryxShape2d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    baryx: std::sync::OnceLock<Result<baryx::BaryxShape2d, PhysicsError2d>>,
}

impl PreparedShape2dInner {
    pub(crate) fn new(source: Collider2d) -> Result<Self, PhysicsError2d> {
        #[cfg(feature = "rapier")]
        let rapier = source.native_shape()?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = baryx::BaryxShape2d::from_collider(&source)?;
        Ok(Self {
            source,
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_shape(&self) -> Result<&baryx::BaryxShape2d, PhysicsError2d> {
        #[cfg(not(feature = "rapier"))]
        {
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| baryx::BaryxShape2d::from_collider(&self.source))
                .as_ref()
                .map_err(|&error| error)
        }
    }
}

/// Backend-encapsulated compound collider geometry.
#[derive(Clone, Debug)]
pub(crate) struct CompoundCollider2dInner {
    #[cfg(feature = "rapier")]
    pub(crate) rapier: rapier2d::prelude::SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    pub(crate) baryx: baryx::BaryxCompound2d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    baryx: std::sync::OnceLock<Result<baryx::BaryxCompound2d, PhysicsError2d>>,
}

impl CompoundCollider2dInner {
    pub(crate) fn from_parts(
        parts: &[CompoundPart2d],
        #[cfg(feature = "rapier")] rapier: rapier2d::prelude::SharedShape,
    ) -> Result<Self, PhysicsError2d> {
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = baryx::BaryxCompound2d::from_parts(parts)?;
        #[cfg(feature = "rapier")]
        let _ = parts;
        Ok(Self {
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_compound(
        &self,
        parts: &[CompoundPart2d],
    ) -> Result<&baryx::BaryxCompound2d, PhysicsError2d> {
        #[cfg(not(feature = "rapier"))]
        {
            let _ = parts;
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| baryx::BaryxCompound2d::from_parts(parts))
                .as_ref()
                .map_err(|&error| error)
        }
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
