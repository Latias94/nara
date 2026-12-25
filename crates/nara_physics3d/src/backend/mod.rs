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

#[derive(Clone, Debug)]
pub(crate) struct PreparedShape3dInner {
    #[allow(dead_code)]
    pub(crate) source: Collider3d,
    #[cfg(feature = "rapier")]
    pub(crate) rapier: rapier3d::prelude::SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    pub(crate) baryx: baryx::BaryxShape3d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    pub(crate) baryx: std::sync::OnceLock<Result<baryx::BaryxShape3d, PhysicsError3d>>,
}

impl PreparedShape3dInner {
    pub(crate) fn new(shape: &Collider3d) -> Result<Self, PhysicsError3d> {
        #[cfg(feature = "rapier")]
        let rapier = shape.native_shape()?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = baryx::BaryxShape3d::from_collider(shape)?;
        Ok(Self {
            source: shape.clone(),
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_shape(&self) -> Result<&baryx::BaryxShape3d, PhysicsError3d> {
        #[cfg(not(feature = "rapier"))]
        {
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| baryx::BaryxShape3d::from_collider(&self.source))
                .as_ref()
                .map_err(|&error| error)
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompoundCollider3dInner {
    #[cfg(feature = "rapier")]
    pub(crate) rapier: rapier3d::prelude::SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    pub(crate) baryx: baryx::BaryxCompound3d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    pub(crate) baryx: std::sync::OnceLock<Result<baryx::BaryxCompound3d, PhysicsError3d>>,
}

impl CompoundCollider3dInner {
    pub(crate) fn new(parts: &[(PhysicsPose3d, Collider3d)]) -> Result<Self, PhysicsError3d> {
        #[cfg(feature = "rapier")]
        let rapier = crate::collider::build_rapier_compound(parts)?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = baryx::BaryxCompound3d::from_parts(parts)?;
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
        parts: &[(PhysicsPose3d, Collider3d)],
    ) -> Result<&baryx::BaryxCompound3d, PhysicsError3d> {
        #[cfg(not(feature = "rapier"))]
        {
            let _ = parts;
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| baryx::BaryxCompound3d::from_parts(parts))
                .as_ref()
                .map_err(|&error| error)
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CharacterController3dInner {
    #[cfg(feature = "rapier")]
    pub(crate) rapier: crate::character::RapierCharacter3d,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    pub(crate) baryx: baryx::BaryxCharacter3d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    pub(crate) baryx: std::sync::OnceLock<Result<baryx::BaryxCharacter3d, PhysicsError3d>>,
}

impl CharacterController3dInner {
    pub(crate) fn new(
        shape: &Collider3d,
        config: CharacterConfig3d,
        up: nara_core::Vec3,
    ) -> Result<Self, PhysicsError3d> {
        #[cfg(feature = "rapier")]
        let rapier = crate::character::RapierCharacter3d::new(shape, config, up)?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = baryx::BaryxCharacter3d::new(shape, config, up)?;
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
    pub(crate) fn baryx_controller(
        &self,
        shape: &Collider3d,
        config: CharacterConfig3d,
        up: nara_core::Vec3,
    ) -> Result<&baryx::BaryxCharacter3d, PhysicsError3d> {
        #[cfg(not(feature = "rapier"))]
        {
            let _ = (shape, config, up);
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| baryx::BaryxCharacter3d::new(shape, config, up))
                .as_ref()
                .map_err(|&error| error)
        }
    }
}
