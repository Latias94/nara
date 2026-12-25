/// The backend and numerical configuration compiled into a physics plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicsProvenance {
    pub engine: &'static str,
    pub version: &'static str,
    pub features: [&'static str; 4],
    /// Rapier's deterministic feature selects scalar Glam math. Its built-in solver still
    /// uses four lanes, implemented in hardware or emulated according to the target.
    pub math: &'static str,
    pub solver_lanes: u8,
    pub target_triple: &'static str,
    pub build_profile: &'static str,
}

impl PhysicsProvenance {
    #[must_use]
    pub const fn rapier(
        engine: &'static str,
        version: &'static str,
        dimension: &'static str,
    ) -> Self {
        Self {
            engine,
            version,
            features: [dimension, "enhanced-determinism", "f32", "std"],
            math: "scalar-math",
            solver_lanes: 4,
            target_triple: env!("NARA_PHYSICS_TARGET"),
            build_profile: env!("NARA_PHYSICS_PROFILE"),
        }
    }

    #[must_use]
    pub const fn baryx(
        engine: &'static str,
        version: &'static str,
        dimension: &'static str,
    ) -> Self {
        Self {
            engine,
            version,
            features: [dimension, "deterministic", "f32", "std"],
            math: "scalar-math",
            solver_lanes: 1,
            target_triple: env!("NARA_PHYSICS_TARGET"),
            build_profile: env!("NARA_PHYSICS_PROFILE"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PhysicsProvenance;

    #[test]
    fn baryx_provenance_records_deterministic_scalar_configuration() {
        const PROVENANCE: PhysicsProvenance = PhysicsProvenance::baryx("baryx-3d", "0.2.0", "dim3");
        assert_eq!(PROVENANCE.engine, "baryx-3d");
        assert_eq!(PROVENANCE.version, "0.2.0");
        assert_eq!(PROVENANCE.features, ["dim3", "deterministic", "f32", "std"]);
        assert_eq!(PROVENANCE.math, "scalar-math");
        assert_eq!(PROVENANCE.solver_lanes, 1);
        assert!(!PROVENANCE.target_triple.is_empty());
        assert!(!PROVENANCE.build_profile.is_empty());

        let rapier = PhysicsProvenance::rapier("rapier3d", "0.36.1", "dim3");
        assert_eq!(PROVENANCE.target_triple, rapier.target_triple);
        assert_eq!(PROVENANCE.build_profile, rapier.build_profile);
        assert_ne!(PROVENANCE.engine, rapier.engine);
    }
}
