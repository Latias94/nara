use nara_render_core::gpu::ViewStepId;

pub(in crate::gpu) mod texture {
    use nara_render_core::gpu::GraphResourceKey;
    // Declaring a stock attachment also reserves its indexed and scoped aliases.
    macro_rules! attachments {
        ($($id:ident => $name:expr),* $(,)?) => {
            $(pub(in crate::gpu) const $id: GraphResourceKey = GraphResourceKey::new("nara.3d", $name);)*

            pub(in crate::gpu::schedule) fn reserved(resource: GraphResourceKey) -> bool {
                resource.domain == "nara.3d" && (matches!(GraphResourceKey::new("nara.3d", resource.name), $($id)|*)
                    || matches!(resource.name, "previous_depth" | "previous_normals" | crate::Render3dShared::REACTIVE_MASK_LABEL))
            }
        };
    }
    attachments! {
        DEPTH => "3d.depth",
        DEPTH_SNAPSHOT => "3d.opaque_depth",
        NORMAL => "3d.normal",
        VELOCITY => "3d.velocity",
        VELOCITY_SAMPLES => "3d.velocity_samples",
        PREVIOUS_VELOCITY => "3d.previous_velocity",
        CSM => "3d.cascades",
        ATLAS => "3d.local_shadow_atlas",
        GTAO_RAW => "3d.gtao_raw",
        GTAO => "3d.gtao_filtered",
        ENVIRONMENT_BAKE => "3d.ibl_radiance",
        PROBE_RADIANCE => "3d.probe_radiance",
        COLOR => "3d.color",
        RESOLVE_COLOR => "3d.resolve_color",
        COPY_SOURCE => "3d.copy_source",
        COPY_DESTINATION => "3d.copy_destination",
        OPAQUE_COLOR => "3d.scene_color_copy",
        OIT_ACCUM => "3d.oit_accum",
        OIT_REVEAL => "3d.oit_reveal",
        XRAY_COLOR => "3d.xray_color",
        XRAY_DEPTH => "3d.xray_depth",
        DECAL_EXCLUSIONS => "3d.decal_exclusions",
        SSR_SURFACE => crate::Render3dShared::SSR_SURFACE_LABEL,
        SSR_F0 => crate::Render3dShared::SSR_F0_LABEL,
        SSR_ENVIRONMENT => crate::Render3dShared::SSR_ENVIRONMENT_LABEL,
        OUTLINE => "3d.outline",
        BLOOM_MASK => crate::Render3dShared::BLOOM_MASK_LABEL,
        TRANSMISSION_RESOLVE => "3d.transmission_resolve",
        SCENE_COLOR_MIPS => "3d.scene_color_mips",
        FEATURE_SCRATCH => "3d.feature_scratch",
    }
}

pub(in crate::gpu) const MATERIAL_REACTIVE: ViewStepId = ViewStepId::new("material_reactive");
pub(in crate::gpu) const CLEAR: ViewStepId = ViewStepId::new("clear");
pub(in crate::gpu) const CSM: ViewStepId = ViewStepId::new("csm");
pub(in crate::gpu) const ATLAS: ViewStepId = ViewStepId::new("atlas");
pub(in crate::gpu) const DEPTH: ViewStepId = ViewStepId::new("depth");
pub(in crate::gpu) const OPAQUE: ViewStepId = ViewStepId::new("opaque");
pub(in crate::gpu) const MTOON_OUTLINE: ViewStepId = ViewStepId::new("mtoon_outline");
pub(in crate::gpu) const XRAY_SILHOUETTE: ViewStepId = ViewStepId::new("xray_silhouette");
pub(in crate::gpu) const XRAY_COMPOSITE: ViewStepId = ViewStepId::new("xray_composite");
pub(in crate::gpu) const TRANSPARENT_Z_WRITE: ViewStepId = ViewStepId::new("transparent_z_write");
pub(in crate::gpu) const TRANSPARENT_PRE_OIT: ViewStepId = ViewStepId::new("transparent_pre_oit");
pub(in crate::gpu) const TRANSPARENT: ViewStepId = ViewStepId::new("transparent");
pub(in crate::gpu) const OIT_ACCUM: ViewStepId = ViewStepId::new("oit_accum");
pub(in crate::gpu) const OIT_REACTIVE: ViewStepId = ViewStepId::new("oit_reactive");
pub(in crate::gpu) const OIT_COMPOSITE: ViewStepId = ViewStepId::new("oit_composite");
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
pub(in crate::gpu) const BLOOM_MASK_FIRST: ViewStepId = ViewStepId::new("bloom_mask_first");
pub(in crate::gpu) const BLOOM_MASK_NEXT: ViewStepId = ViewStepId::new("bloom_mask_next");
pub(in crate::gpu) const BLOOM_MASK_RESOLVE: ViewStepId = ViewStepId::new("bloom_mask_resolve");
pub(in crate::gpu) const BLOOM_MASK_RESOLVE_LOAD: ViewStepId =
    ViewStepId::new("bloom_mask_resolve_load");
pub(in crate::gpu) const DEPTH_LOAD: ViewStepId = ViewStepId::new("depth_load");
pub(in crate::gpu) const DEPTH_RESOLVE_LOAD: ViewStepId = ViewStepId::new("depth_resolve_load");
pub(in crate::gpu) const NORMAL: ViewStepId = ViewStepId::new("normal");
pub(in crate::gpu) const NORMAL_LOAD: ViewStepId = ViewStepId::new("normal_load");
pub(in crate::gpu) const AFTER_TRANSPARENT: ViewStepId = ViewStepId::new("after_transparent");
pub(in crate::gpu) const DECAL_EXCLUSIONS: ViewStepId = ViewStepId::new("decal_exclusions");
pub(in crate::gpu) const EXPORT_REACTIVE: ViewStepId = ViewStepId::new("export_reactive");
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
pub(in crate::gpu) const FEATURE_DEPTH_SURFACES: ViewStepId =
    ViewStepId::new("feature_depth_surfaces");
pub(in crate::gpu) const MOTION_SEED: ViewStepId = ViewStepId::new("motion_seed");
pub(in crate::gpu) const MOTION_INPUTS: ViewStepId = ViewStepId::new("motion_inputs");
pub(in crate::gpu) const MOTION_BACKGROUND: ViewStepId = ViewStepId::new("motion_background");
pub(in crate::gpu) const MOTION_OPAQUE: ViewStepId = ViewStepId::new("motion_opaque");
pub(in crate::gpu) const MOTION: ViewStepId = ViewStepId::new("motion");
pub(in crate::gpu) const FEATURE_NORMAL_MSAA: ViewStepId = ViewStepId::new("feature_normal_msaa");
pub(in crate::gpu) const FEATURE_VELOCITY_MSAA: ViewStepId =
    ViewStepId::new("feature_velocity_msaa");
pub(in crate::gpu) const FEATURE_BLOOM_MASK_MSAA: ViewStepId =
    ViewStepId::new("feature_bloom_mask_msaa");
pub(in crate::gpu) const MOTION_RESOLVE: ViewStepId = ViewStepId::new("motion_resolve");
pub(in crate::gpu) const REFLECTANCE: ViewStepId = ViewStepId::new("reflectance");
pub(in crate::gpu) const SSR_DELTA: ViewStepId = ViewStepId::new("ssr_delta");
pub(in crate::gpu) const SSR_RESOLVE: ViewStepId = ViewStepId::new("ssr_resolve");
pub(in crate::gpu) const OPAQUE_COMPOSITE: ViewStepId = ViewStepId::new("opaque_composite");
// Water-2A: AfterOpaque features declaring OPAQUE_DEPTH run right before 3d.scene_color_copy.
pub(in crate::gpu) const OPAQUE_PROJECT: ViewStepId = ViewStepId::new("opaque_project");
pub(in crate::gpu) const PROBE_CAPTURE: ViewStepId = ViewStepId::new("probe_capture");
pub(in crate::gpu) const SHADING_NORMALS: ViewStepId = ViewStepId::new("shading_normals");
pub(in crate::gpu) const FINAL_SHADING_NORMALS: ViewStepId =
    ViewStepId::new("final_shading_normals");
pub(in crate::gpu) const SHADING_NORMALS_RESOLVE: ViewStepId =
    ViewStepId::new("shading_normals_resolve");
pub(in crate::gpu) const VIEW_METADATA: ViewStepId = ViewStepId::new("view_metadata");
