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
}
