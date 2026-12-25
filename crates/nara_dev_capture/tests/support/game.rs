use super::*;
use nara_animation::MeshSkin3d;
use nara_asset::{
    TextureRef,
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, SkeletonAsset,
        SkeletonJoint, VertexSkin,
    },
};
use nara_render_3d::{
    AutoExposure3d, Camera, CameraProjection, Gpu3dPass, Mesh3d, StandardMaterial, TaaSettings,
    geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewPipelineId,
    ViewportRect, gpu::FrameReadback,
};
use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
use std::{sync::Arc, time::Duration};

pub struct Game {
    pub world: World,
    cube: nara_ecs::Entity,
    pub renderer: Renderer,
    views: ExtractedViews,
    target: RenderImagePacket,
    source: RenderFrameSourceGeneration,
}
impl Game {
    pub fn new(gpu: GpuContext) -> Self {
        let mut renderer = Renderer::new(gpu);
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
            .unwrap();
        let mut world = World::new();
        let extent = Extent2d::new(SIDE, SIDE).unwrap();
        let target =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let projection = CameraProjection::Orthographic {
            zoom: 1.,
            height: 8.,
            near: 0.1,
            far: 20.,
        };
        let pose = pos(0., 0., 8.);
        let camera = world
            .spawn((
                Camera {
                    projection,
                    ..Camera::pbr_3d()
                },
                pose,
                TaaSettings::default(),
                AutoExposure3d::default(),
            ))
            .id();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(target.image()),
            viewport,
            mapping: projection
                .view_mapping(pose.matrix(), viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let cube = geometry::cuboid(Vec3::splat(1.25)).unwrap();
        let cube = world
            .spawn((
                identity(1),
                Mesh3d::from_mesh(cube),
                StandardMaterial::unlit(Color::ORANGE),
                pos(-2., 1.6, 0.),
            ))
            .id();
        let mask = Material3dAsset::new(Material3dDescriptor {
            base_color_texture: Some(TextureRef::inline(hole()).into()),
            alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
            double_sided: true,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            identity(2),
            quad(-1., 1., 1., None),
            StandardMaterial::from_asset(mask),
            pos(0., 0., 0.),
        ));
        limb(&mut world);
        let records = [-2., 0., 2.].map(|x| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(x, -2.5, 0.)),
            ..Default::default()
        });
        let mut multi = MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::splat(0.8)).unwrap(),
            MultiMesh3dInstances::new(records).unwrap(),
        );
        multi.material = Some(StandardMaterial::from_color(Color::GREEN).0);
        world.spawn((identity(4), multi, pos(0., 0., 0.)));
        Self {
            cube,
            world,
            renderer,
            views,
            target,
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        }
    }
    pub fn frame(&mut self, stamp: u64) -> Vec<u8> {
        if stamp == 2 {
            self.world.entity_mut(self.cube).insert(pos(-1.5, 1.6, 0.));
        }
        let mut builder = RenderFrameBuilder::new(self.source, stamp, &self.views);
        builder.add_image(self.target);
        let output = self
            .renderer
            .render_frame(&self.world, &builder.build().unwrap(), &[])
            .unwrap();
        assert!(
            output
                .report
                .draw_calls(nara_render_core::RenderFrameTarget::Image(self.target))
                > 0
        );
        let pixels = FrameReadback::default()
            .read_image_rgba8(
                self.renderer.context(),
                &output.images[0].1,
                Duration::from_secs(15),
            )
            .unwrap();
        self.renderer.check_errors().unwrap();
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[..3] != pixels[..3]),
            "blank stock game frame"
        );
        pixels
    }
}
pub(super) fn quad(left: f32, right: f32, h: f32, skin: Option<Vec<VertexSkin>>) -> Mesh3d {
    let positions = vec![
        Vec3::new(left, -h, 0.),
        Vec3::new(right, -h, 0.),
        Vec3::new(right, h, 0.),
        Vec3::new(left, h, 0.),
    ];
    let attrs = MeshAttributes {
        normals: Some(vec![Vec3::Z; 4]),
        tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
        skin,
        ..Default::default()
    };
    Mesh3d::from_mesh(MeshAsset::new(positions, vec![0, 1, 2, 0, 2, 3], attrs).unwrap())
}
fn limb(world: &mut World) {
    let bind = Affine3A::from_translation(Vec3::new(2., 0., 0.));
    let root = world.spawn(GlobalTransform::from_affine(bind)).id();
    let tip = world
        .spawn(GlobalTransform::from_affine(
            bind * Affine3A::from_rotation_z(std::f32::consts::FRAC_PI_2),
        ))
        .id();
    let joints = (0..2)
        .map(|i| SkeletonJoint {
            name: format!("joint{i}"),
            parent: (i == 1).then_some(0),
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        })
        .collect();
    let skin = MeshSkin3d::new(Arc::new(SkeletonAsset::new(joints).unwrap()), [root, tip]).unwrap();
    let weights = [0, 1, 1, 0]
        .map(|j| VertexSkin {
            joints: [j, 0, 0, 0],
            weights: [1., 0., 0., 0.],
        })
        .to_vec();
    world.spawn((
        identity(3),
        quad(0., 2., 0.35, Some(weights)),
        skin,
        GlobalTransform::from_affine(bind),
        StandardMaterial::from_asset(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::CYAN,
                double_sided: true,
                ..Default::default()
            })
            .unwrap(),
        ),
    ));
}
