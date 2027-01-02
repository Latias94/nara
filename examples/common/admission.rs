use nara::{
    prelude::{Extent2d, RenderTarget},
    render_wgpu::{OffscreenRunner, ReconstructionMode},
};

pub fn verify(
    runner: &OffscreenRunner,
    primary: RenderTarget,
    display: Extent2d,
) -> Result<Extent2d, &'static str> {
    let reports = runner.renderer().admission_reports();
    let mut admitted = None;
    for report in reports {
        let r = report.resolution.render_rect.extent();
        let d = report.resolution.display_rect.extent();
        let allocation = report.resolved.render_allocation;
        println!(
            "view={:?} target={:?} R={}x{} D={}x{} mode={:?} fallback={:?}",
            report.view_id,
            report.target,
            r.width,
            r.height,
            d.width,
            d.height,
            report.resolved.reconstruction,
            report.reason
        );
        if report.target == primary {
            if d != display
                || !matches!(
                    report.requested.reconstruction,
                    ReconstructionMode::BuiltinTier0 | ReconstructionMode::BuiltinTier1
                )
            {
                return Err("primary display or temporal request does not match the benchmark");
            }
            admitted = Some(r);
        }
        if r.width > allocation.width
            || r.height > allocation.height
            || r.width > d.width
            || r.height > d.height
            || report.resolution.render_allocation != allocation
            || (report.resolved.reconstruction != report.requested.reconstruction
                && report.reason.is_none())
        {
            return Err("inconsistent DRS admission");
        }
    }
    admitted.ok_or("missing primary DRS admission")
}
