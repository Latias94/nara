use super::*;

#[test]
fn offscreen_multitexture_extraction_preserves_diagnostics_with_two_or_zero_views() {
    let materials = multitexture_materials("test.offscreen-multitexture");
    let generation = materials.current("test.offscreen-multitexture").unwrap();
    let palette = nara_asset::allocate_anonymous_handle().unwrap();
    let accent = nara_asset::allocate_anonymous_handle().unwrap();
    let missing = nara_asset::allocate_anonymous_handle().unwrap();
    let parameters = PaletteParameters {
        x: 0.25,
        y: 0.75,
        z: 0.0,
        w: 0.0,
    };
    let binding = generation
        .bind(
            &parameters,
            BTreeMap::from([
                ("accent".to_owned(), nara_asset::TextureRef::handle(accent)),
                (
                    "palette".to_owned(),
                    nara_asset::TextureRef::handle(palette),
                ),
            ]),
        )
        .unwrap();
    let missing_binding = generation
        .bind(
            &parameters,
            BTreeMap::from([
                ("accent".to_owned(), nara_asset::TextureRef::handle(accent)),
                (
                    "palette".to_owned(),
                    nara_asset::TextureRef::handle(missing),
                ),
            ]),
        )
        .unwrap();
    let both_missing_binding = generation
        .bind(
            &parameters,
            BTreeMap::from([
                ("accent".to_owned(), nara_asset::TextureRef::handle(missing)),
                (
                    "palette".to_owned(),
                    nara_asset::TextureRef::handle(missing),
                ),
            ]),
        )
        .unwrap();
    let mut images = Assets::<ImageAsset>::default();
    let mut states = AssetStates::default();
    let mut events = AssetEvents::default();
    let palette_snapshot = publish_image_snapshot(
        palette,
        vec![255; 16],
        &mut images,
        &mut states,
        &mut events,
    );
    let accent_snapshot = publish_image_snapshot(
        accent,
        [255, 0, 0, 255].repeat(4),
        &mut images,
        &mut states,
        &mut events,
    );
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.insert_resource(images);
    world.insert_resource(states);
    let cameras = [spawn_camera(world), spawn_camera(world)];
    let offscreen = Transform::from_translation(Vec2::splat(10_000.0).extend(0.0));
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE),
        offscreen,
        missing_binding,
    ));
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE),
        offscreen,
        both_missing_binding,
    ));
    let base_missing = world
        .spawn((
            Sprite::from_image(missing, Vec2::ONE),
            offscreen,
            binding.clone(),
        ))
        .id();
    let invalid_uv = world
        .spawn((
            Sprite::from_image(missing, Vec2::ONE)
                .with_texture_region(TextureRegion::new(Vec2::ZERO, Vec2::splat(-1.0))),
            offscreen,
            binding.clone(),
        ))
        .id();
    let visible = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::default(),
            binding.clone(),
        ))
        .id();
    app.add_systems(CoreStage::Update, move |world: &mut World| {
        if world.resource::<nara_app::RealTime>().frame == 2 {
            for camera in cameras {
                world.entity_mut(camera).remove::<Camera>();
            }
        }
    })
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    let extracted = world.resource::<ExtractedSprites>().as_slice();
    assert_eq!(
        extracted.iter().map(|draw| draw.entity).collect::<Vec<_>>(),
        vec![base_missing, invalid_uv, visible]
    );
    let queued = world.resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(queued.len(), 2);
    for (view_index, item) in queued.iter().enumerate() {
        assert_eq!(item.view_index, view_index);
        assert_eq!(item.entity, visible);
        assert_eq!(item.source_order, 2);
        let captured = item.material_extension.as_ref().unwrap();
        assert_eq!(captured.binding, binding);
        assert_eq!(
            captured.textures,
            vec![
                (1, PreparedTexture2d::Image(palette_snapshot.clone())),
                (3, PreparedTexture2d::Image(accent_snapshot.clone()))
            ]
        );
        assert!(Arc::ptr_eq(
            extracted[2].material_extension.as_ref().unwrap(),
            captured
        ));
    }
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.queued_items, 2);
    assert_eq!(stats.unprepared_textures, 3);
    assert_eq!(stats.invalid_texture_regions, 1);

    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert!(world.resource::<ExtractedViews>().is_empty());
    assert!(world.resource::<QueuedSpriteItems>().is_empty());
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.queued_items, 0);
    assert_eq!(stats.unprepared_textures, 3);
    assert_eq!(stats.invalid_texture_regions, 1);
    runtime.finish().unwrap();
}

#[test]
fn sliced_draw_keeps_one_image_generation_when_prepare_publishes_replacements() {
    use nara_ecs::Mut;
    use nara_render_2d::sprite::{NineSlice, SpriteScaleMode};

    let materials = multitexture_materials("test.sliced-snapshot");
    let base = nara_asset::allocate_anonymous_handle().unwrap();
    let accent = nara_asset::allocate_anonymous_handle().unwrap();
    let binding = materials
        .current("test.sliced-snapshot")
        .unwrap()
        .bind(
            &PaletteParameters {
                x: 0.0,
                y: 1.0,
                z: 0.0,
                w: 0.0,
            },
            BTreeMap::from([
                ("palette".to_owned(), nara_asset::TextureRef::handle(base)),
                ("accent".to_owned(), nara_asset::TextureRef::handle(accent)),
            ]),
        )
        .unwrap();
    let image = |size: u32, value: u8| {
        ImageAsset::new(
            ImageExtent::new(size, size),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![value; (size * size * 4) as usize],
        )
        .unwrap()
    };
    let mut images = Assets::<ImageAsset>::default();
    let mut states = AssetStates::default();
    let mut events = AssetEvents::default();
    images
        .commit_loaded(base, image(4, 42), &mut states, &mut events)
        .unwrap();
    images
        .commit_loaded(accent, image(2, 64), &mut states, &mut events)
        .unwrap();
    let first_base = PreparedImageSnapshot::capture(base, &images, &states).unwrap();
    let first_accent = PreparedImageSnapshot::capture(accent, &images, &states).unwrap();
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.insert_resource(images);
    world.insert_resource(states);
    spawn_camera(world);
    world.spawn((
        Sprite::from_image(base, Vec2::splat(12.0))
            .with_scale_mode(SpriteScaleMode::Sliced(NineSlice::new(1.0, 1.0, 1.0, 1.0))),
        binding,
    ));
    app.add_systems(
        CoreStage::Prepare,
        (move |world: &mut World| {
            if world.resource::<nara_app::RealTime>().frame == 1 {
                world.resource_scope(|world, mut images: Mut<Assets<ImageAsset>>| {
                    let mut states = world.resource_mut::<AssetStates>();
                    let mut events = AssetEvents::default();
                    images
                        .commit_loaded(base, image(8, 84), &mut states, &mut events)
                        .unwrap();
                    images
                        .commit_loaded(accent, image(2, 128), &mut states, &mut events)
                        .unwrap();
                });
            }
        })
        .before(nara_render_core::image::prepare_images),
    )
    .unwrap();

    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let first = runtime.world().resource::<SpriteBatches>().clone();
    let prepared = runtime.world().resource::<PreparedImages>();
    let next_base = prepared.get(image_resource_key(base)).unwrap().clone();
    let next_accent = prepared.get(image_resource_key(accent)).unwrap().clone();
    assert_ne!(first_base.identity(), next_base.identity());
    assert_ne!(first_accent.identity(), next_accent.identity());

    runtime.drive(Duration::ZERO).unwrap();
    let second = runtime.world().resource::<SpriteBatches>();
    for (batches, base, accent, border) in [
        (&first, first_base, first_accent, 0.25),
        (second, next_base, next_accent, 0.125),
    ] {
        assert_eq!(batches.len(), 1);
        let batch = &batches.as_slice()[0];
        assert_eq!(batch.instances.len(), 9);
        assert_eq!(
            batch.instances[0].uv,
            TextureUvRect::new(Vec2::ZERO, Vec2::splat(border))
        );
        assert_eq!(
            batch.image.as_ref().and_then(|texture| texture.asset()),
            Some(&base)
        );
        assert_eq!(
            batch.material_extension.as_ref().unwrap().textures,
            vec![
                (1, PreparedTexture2d::Image(base)),
                (3, PreparedTexture2d::Image(accent))
            ]
        );
    }
    runtime.finish().unwrap();
}

fn multitexture_materials(id: &str) -> Material2dLibrary {
    let mut materials = Material2dLibrary::default();
    materials
        .declare(
            Material2dDeclaration::from_parameters::<PaletteParameters>(
                id,
                1,
                AlphaMode::Opaque,
                vec![
                    MaterialTextureDeclaration::new("accent", "accent_texture", 3).unwrap(),
                    MaterialTextureDeclaration::new("palette", "material_texture", 1).unwrap(),
                ],
            )
            .unwrap(),
        )
        .unwrap();
    let path = AssetPath::new("multitexture.wgsl").unwrap();
    let source = Arc::<str>::from(
        "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
            let palette = textureLoad(material_texture, vec2<i32>(0, 0), 0);
            let accent = textureLoad(accent_texture, vec2<i32>(0, 0), 0);
            let color = palette.rgb * material_parameters.y + accent.rgb * material_parameters.x;
            return vec4<f32>(color * tint.rgb, sampled.a * palette.a * accent.a * tint.a);
        }",
    );
    let read_shader = |_: &AssetPath| Ok(Arc::clone(&source));
    let prepared = materials.prepare_update(id, &[path], read_shader).unwrap();
    materials.publish(&prepared, read_shader).unwrap();
    materials
}

fn publish_image_snapshot(
    handle: Handle<ImageAsset>,
    pixels: Vec<u8>,
    images: &mut Assets<ImageAsset>,
    states: &mut AssetStates,
    events: &mut AssetEvents,
) -> PreparedImageSnapshot {
    let image = test_image_with_pixels(pixels);
    images.commit_loaded(handle, image, states, events).unwrap();
    PreparedImageSnapshot::capture(handle, images, states).unwrap()
}

fn spawn_camera(world: &mut World) -> Entity {
    world
        .spawn((
            Camera {
                target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                ..Camera::default()
            },
            Transform::default(),
        ))
        .id()
}
