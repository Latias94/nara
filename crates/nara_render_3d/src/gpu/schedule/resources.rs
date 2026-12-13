use nara_render_core::gpu::ViewStepId;

pub(in crate::gpu) mod texture {
    use nara_render_core::gpu::GraphResourceKey;
    pub(in crate::gpu) const DEPTH: GraphResourceKey = GraphResourceKey::new("nara.3d", "3d.depth");
    pub(in crate::gpu) const DEPTH_SNAPSHOT: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.opaque_depth");
    pub(in crate::gpu) const NORMAL: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.normal");
    pub(in crate::gpu) const VELOCITY: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.velocity");
    pub(in crate::gpu) const VELOCITY_SAMPLES: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.velocity_samples");
    pub(in crate::gpu) const PREVIOUS_VELOCITY: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.previous_velocity");
    pub(in crate::gpu) const CSM: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.cascades");
    pub(in crate::gpu) const ATLAS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.local_shadow_atlas");
    pub(in crate::gpu) const GTAO_RAW: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.gtao_raw");
    pub(in crate::gpu) const GTAO: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.gtao_filtered");
    pub(in crate::gpu) const ENVIRONMENT_BAKE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ibl_radiance");
    pub(in crate::gpu) const PROBE_RADIANCE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.probe_radiance");
    pub(in crate::gpu) const COLOR: GraphResourceKey = GraphResourceKey::new("nara.3d", "3d.color");
    pub(in crate::gpu) const RESOLVE_COLOR: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.resolve_color");
    pub(in crate::gpu) const COPY_SOURCE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.copy_source");
    pub(in crate::gpu) const COPY_DESTINATION: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.copy_destination");
    pub(in crate::gpu) const OPAQUE_COLOR: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.scene_color_copy");
    pub(in crate::gpu) const DECAL_EXCLUSIONS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.decal_exclusions");
    pub(in crate::gpu) const SSR_SURFACE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.surface");
    pub(in crate::gpu) const SSR_F0: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.f0");
    pub(in crate::gpu) const SSR_ENVIRONMENT: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.environment");
    pub(in crate::gpu) const OUTLINE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.outline");
    pub(in crate::gpu) const TRANSMISSION_RESOLVE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.transmission_resolve");
    pub(in crate::gpu) const SCENE_COLOR_MIPS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.scene_color_mips");
    pub(in crate::gpu) const FEATURE_SCRATCH: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.feature_scratch");
}

pub(in crate::gpu) const CLEAR: ViewStepId = ViewStepId::new("clear");
pub(in crate::gpu) const CSM: ViewStepId = ViewStepId::new("csm");
pub(in crate::gpu) const ATLAS: ViewStepId = ViewStepId::new("atlas");
pub(in crate::gpu) const DEPTH: ViewStepId = ViewStepId::new("depth");
pub(in crate::gpu) const OPAQUE: ViewStepId = ViewStepId::new("opaque");
pub(in crate::gpu) const TRANSPARENT: ViewStepId = ViewStepId::new("transparent");
pub(in crate::gpu) const MSAA_SEED: ViewStepId = ViewStepId::new("msaa_seed");
pub(in crate::gpu) const DEPTH_RESOLVE: ViewStepId = ViewStepId::new("depth_resolve");
pub(in crate::gpu) const IBL_BAKE: ViewStepId = ViewStepId::new("ibl_bake");
pub(in crate::gpu) const GTAO: ViewStepId = ViewStepId::new("gtao");
pub(in crate::gpu) const GTAO_BLUR: ViewStepId = ViewStepId::new("gtao_blur");
pub(in crate::gpu) const OPAQUE_HISTORY: ViewStepId = ViewStepId::new("opaque_history");
pub(in crate::gpu) const DECALS: ViewStepId = ViewStepId::new("decals");
pub(in crate::gpu) const OUTLINE_FIRST: ViewStepId = ViewStepId::new("outline_first");
pub(in crate::gpu) const OUTLINE_NEXT: ViewStepId = ViewStepId::new("outline_next");
pub(in crate::gpu) const OUTLINE_CLEAR: ViewStepId = ViewStepId::new("outline_clear");
pub(in crate::gpu) const DEPTH_LOAD: ViewStepId = ViewStepId::new("depth_load");
pub(in crate::gpu) const DEPTH_RESOLVE_LOAD: ViewStepId = ViewStepId::new("depth_resolve_load");
pub(in crate::gpu) const NORMAL: ViewStepId = ViewStepId::new("normal");
pub(in crate::gpu) const NORMAL_LOAD: ViewStepId = ViewStepId::new("normal_load");
pub(in crate::gpu) const AFTER_TRANSPARENT: ViewStepId = ViewStepId::new("after_transparent");
pub(in crate::gpu) const DECAL_EXCLUSIONS: ViewStepId = ViewStepId::new("decal_exclusions");
pub(in crate::gpu) const SCENE_COLOR_COPY: ViewStepId = ViewStepId::new("scene_color_copy");
pub(in crate::gpu) const SCENE_COLOR_OPAQUE: ViewStepId = ViewStepId::new("scene_color_opaque");
pub(in crate::gpu) const CULL_MAIN: ViewStepId = ViewStepId::new("cull_main");
pub(in crate::gpu) const HIZ_PASS_ONE: ViewStepId = ViewStepId::new("hiz_pass_one");
pub(in crate::gpu) const CULL_RECOVER: ViewStepId = ViewStepId::new("cull_recover");
pub(in crate::gpu) const DEPTH_RECOVER: ViewStepId = ViewStepId::new("depth_recover");
pub(in crate::gpu) const HIZ_HISTORY: ViewStepId = ViewStepId::new("hiz_history");
pub(in crate::gpu) const CLEAR_VIEWPORT: ViewStepId = ViewStepId::new("clear_viewport");
pub(in crate::gpu) const DEPTH_COPY: ViewStepId = ViewStepId::new("depth_copy");
pub(in crate::gpu) const BEFORE_TRANSPARENT: ViewStepId = ViewStepId::new("before_transparent");
pub(in crate::gpu) const FEATURE_SCRATCH: ViewStepId = ViewStepId::new("feature_scratch");
pub(in crate::gpu) const SHARED_PREPARE: ViewStepId = ViewStepId::new("shared_prepare");
pub(in crate::gpu) const AUTO_EXPOSURE: ViewStepId = ViewStepId::new("auto_exposure");
pub(in crate::gpu) const MOTION_BACKGROUND: ViewStepId = ViewStepId::new("motion_background");
pub(in crate::gpu) const MOTION: ViewStepId = ViewStepId::new("motion");
pub(in crate::gpu) const MOTION_LOAD: ViewStepId = ViewStepId::new("motion_load");
pub(in crate::gpu) const MOTION_RESOLVE: ViewStepId = ViewStepId::new("motion_resolve");
pub(in crate::gpu) const REFLECTANCE: ViewStepId = ViewStepId::new("reflectance");
pub(in crate::gpu) const SSR_RESOLVE: ViewStepId = ViewStepId::new("ssr_resolve");
pub(in crate::gpu) const OPAQUE_COMPOSITE: ViewStepId = ViewStepId::new("opaque_composite");
pub(in crate::gpu) const PROBE_CAPTURE: ViewStepId = ViewStepId::new("probe_capture");
pub(in crate::gpu) const SHADING_NORMALS: ViewStepId = ViewStepId::new("shading_normals");
pub(in crate::gpu) const SHADING_NORMALS_RESOLVE: ViewStepId =
    ViewStepId::new("shading_normals_resolve");
pub(in crate::gpu) const VIEW_METADATA: ViewStepId = ViewStepId::new("view_metadata");
