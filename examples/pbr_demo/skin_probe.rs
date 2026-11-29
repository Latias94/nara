use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::{
        AssetProductRef,
        model::{
            Material3dAsset, Material3dDescriptor, MaterialTexture, MeshAsset, MeshAttributes,
            TextureUvSet, VertexSkin,
        },
    },
    core::{Mat4, Vec4},
    prelude::*,
    render_wgpu::Renderer,
};

use super::{read_image, render_images};

pub(super) fn verify(renderer: &mut Renderer) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(64, 64).unwrap();
    let target = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let world = app.world_mut()?;
    world.resource_mut::<RenderImageTargets>().insert(target);
    world.spawn((
        Camera3d {
            target: RenderTarget::Image(target.image()),
            projection: Projection3d::Orthographic {
                viewport_height: 2.0,
                near: 0.1,
                far: 10.0,
            },
            ..Default::default()
        },
        Transform3d::from_translation(2.0 * Vec3::Z),
    ));

    let normal_map = AssetProductRef::primary("b820a068-da62-41b0-89bd-7e8916baa857".parse()?);
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(normal_map)?;
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0, 222, 222, 255],
        )?,
    );
    let material = StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
        double_sided: true,
        normal_texture: Some(MaterialTexture {
            image: normal_map,
            sampler: Default::default(),
            uv_set: TextureUvSet::Uv0,
        }),
        ..Default::default()
    })?));
    let mesh = Mesh3d(Arc::new(MeshAsset::new(
        [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
            .map(|(x, y)| Vec3::new(x, y, 0.0))
            .to_vec(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tangents: Some(vec![Vec4::new(1.0, 0.0, 0.0, 1.0); 4]),
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                4
            ]),
            ..Default::default()
        },
    )?));
    let visualize = Material3d::from_wgsl(
        "fn material_color(input: MaterialInput) -> vec3f { return vec3f(0.0, max(input.world_normal.yz, vec2f(0.0))); }",
    )?;
    let sample = world
        .spawn((
            mesh,
            material,
            visualize,
            SkinnedMesh::new(vec![Mat4::IDENTITY])?,
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app)?;
    let mut samples = Vec::new();
    for (index, scale_x) in [(1, 1.0), (2, -1.0)] {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world
                        .get_mut::<SkinnedMesh>(sample)
                        .expect("probe mesh exists")
                        .set_joint_matrices(vec![Mat4::from_scale(Vec3::new(scale_x, 1.0, 1.0))])
                })
            })?
            .output?;
        runtime.drive(Duration::from_millis(17))?;
        let output = render_images(renderer, &runtime, index)?;
        let pixels = read_image(renderer.context(), &output, extent)?;
        let at = (extent.height / 2 * extent.width + extent.width / 2) as usize;
        samples.push(pixels[at]);
    }
    for [red, green, blue, alpha] in samples.iter().copied() {
        if red > 16 || green < 160 || blue < 160 || alpha != 255 {
            return Err(format!(
                "reflected skin must preserve +Y and +Z in the tangent basis: {samples:?}"
            )
            .into());
        }
    }
    println!("Mirrored skin normal readbacks: {samples:?}");
    runtime.finish()?;
    Ok(())
}
