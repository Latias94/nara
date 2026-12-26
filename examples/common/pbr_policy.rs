use nara::{
    render_core::ViewPipelineId,
    render_wgpu::RenderPassRegistry,
    render3d::{Gpu3dPass, PbrSpecialization as Spec, PbrSpecializationPolicy as Policy},
};

pub fn configure(registry: &mut RenderPassRegistry) -> Result<(), &'static str> {
    let policy = match std::env::var("NARA_PBR_SPEC_POLICY").as_deref() {
        Ok("coarse") => Policy::CoarseLighting,
        Ok("fog") => Policy::WEB_DEFAULT,
        Ok("selective") => Policy::SelectiveLighting(
            Spec::FOG
                .with(Spec::COOKIES, true)
                .with(Spec::AREA_LIGHTS, true),
        ),
        Ok("fine") | Err(std::env::VarError::NotPresent) => Policy::FineGrained,
        _ => return Err("invalid NARA_PBR_SPEC_POLICY, expected fine, fog, selective or coarse"),
    };
    registry
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
        .ok_or("missing stock 3D view pass")?
        .set_specialization_policy(policy);
    Ok(())
}
