use super::*;
use nara_render_frame::{RenderFramePacket, RenderTarget};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFit {
    Fit,
    Fill,
    Stretch,
    Letterbox,
}
impl VideoFit {
    pub fn rect(self, source: [f32; 2], target: [f32; 2]) -> [f32; 4] {
        let [w, h] = target;
        let [x, y] = source;
        let scale = match self {
            Self::Fit | Self::Letterbox => (w / x).min(h / y),
            Self::Fill => (w / x).max(h / y),
            Self::Stretch => return [0., 0., w, h],
        };
        [
            (w - x * scale) * 0.5,
            (h - y * scale) * 0.5,
            x * scale,
            y * scale,
        ]
    }
}
struct Presentation {
    epoch: GpuEpoch,
    format: wgpu::TextureFormat,
    rect: [f32; 4],
    pipe: wgpu::RenderPipeline,
    groups: Vec<(GpuAllocationId, wgpu::BindGroup)>,
}
pub struct VideoCutscenePass {
    image: Handle<RenderImage2d>,
    target: RenderTarget,
    fit: VideoFit,
    cache: Option<Presentation>,
}
impl VideoCutscenePass {
    pub fn new(image: Handle<RenderImage2d>, target: RenderTarget, fit: VideoFit) -> Self {
        Self {
            image,
            target,
            fit,
            cache: None,
        }
    }
}
fn matches_destination(target: RenderTarget, frame: &RenderFramePacket) -> bool {
    // A secondary window's source ID must never turn it into the primary.
    let primary = if frame.logical_target() == RenderTarget::PrimaryWindow
        || frame
            .views()
            .iter()
            .any(|view| view.target == RenderTarget::PrimaryWindow)
    {
        frame.source_window()
    } else {
        None
    };
    nara_render_frame::frame::targets_match(target, frame.logical_target(), primary)
}
impl RenderPass for VideoCutscenePass {
    fn frame_image_reads(
        &self,
        _: &nara_asset::AssetWorld,
        frame: &RenderFramePacket,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<()> {
        if matches_destination(self.target, frame) {
            read(self.image)
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.cache = None
    }
    fn execute(&mut self, c: &mut RenderPassContext<'_>) -> Result<()> {
        if !matches_destination(self.target, c.frame) {
            return Ok(());
        }
        let Some(out) = c.frame_image_output(self.image) else {
            return Ok(());
        };
        let e = out.extent();
        let dst = c.target.extent;
        let rect = self.fit.rect(
            [e.width as f32, e.height as f32],
            [dst.width as f32, dst.height as f32],
        );
        let format = c.target.format;
        if self
            .cache
            .as_ref()
            .is_none_or(|p| p.epoch != c.epoch || p.format != format || p.rect != rect)
        {
            self.cache = Some(Presentation {
                epoch: c.epoch,
                format,
                rect,
                pipe: pipeline(
                    c.device,
                    include_str!(concat!(env!("OUT_DIR"), "/PRESENT.wgsl")),
                    format,
                ),
                groups: vec![],
            })
        }
        let p = self.cache.as_mut().unwrap();
        let key = out.allocation_id();
        p.groups.retain(|(k, _)| k.is_live());
        let index = if let Some(i) = p.groups.iter().position(|(k, _)| *k == key) {
            i
        } else {
            if p.groups.len() >= 3 {
                p.groups.remove(0);
            }
            let u = buffer(c.device, 16, wgpu::BufferUsages::UNIFORM, true);
            u.get_mapped_range_mut(..)
                .map_err(|_| WgpuRenderError::TargetsBusy)?
                .copy_from_slice(bytemuck::cast_slice(&rect));
            u.unmap();
            let group = bind_group(
                c.device,
                "cutscene",
                &p.pipe.get_bind_group_layout(0),
                &[
                    binding(
                        0,
                        wgpu::BindingResource::TextureView(out.native_view().unwrap()),
                    ),
                    binding(1, u.as_entire_binding()),
                ],
            );
            p.groups.push((key, group));
            p.groups.len() - 1
        };
        let mut pass = begin_color_pass(
            c.encoder,
            c.target.view,
            "cutscene",
            if self.fit == VideoFit::Letterbox {
                wgpu::LoadOp::Clear(wgpu::Color::BLACK)
            } else {
                wgpu::LoadOp::Load
            },
        );
        pass.set_pipeline(&p.pipe);
        pass.set_bind_group(0, &p.groups[index].1, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
fn cutscene_reads_only_the_resolved_window() {
    use RenderTarget::{PrimaryWindow, Window};
    use nara_core::WindowId;
    use nara_render_frame::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};
    let main = Window(WindowId::PRIMARY);
    let other = Window(WindowId::new(7));
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
    );
    let mut window = Default::default();
    builder.add_window(&window, true);
    window.id = WindowId::new(7);
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let world = nara_asset::AssetWorld::new();
    let image = RenderImage2d::allocate_handle().unwrap();
    for target in [PrimaryWindow, main, other] {
        let pass = VideoCutscenePass::new(image, target, VideoFit::Fit);
        for destination in [main, other] {
            let packet = frame.packet(destination).unwrap();
            let mut reads = vec![];
            pass.frame_image_reads(&world, packet, &mut |h| reads.push(h))
                .unwrap();
            let expected = (target == other) == (destination == other);
            assert_eq!(reads, vec![image; usize::from(expected)]);
            assert_eq!(matches_destination(target, packet), expected);
        }
    }
}
