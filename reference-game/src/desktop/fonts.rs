use std::error::Error;

use nara::{
    asset::{
        Assets, Handle, add_asset,
        bmfont::parse_bmfont,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        load_asset_sync,
    },
    ecs::World,
    prelude::{Color, Resource},
    render_core::gpu::RenderMemoryBudget,
    render_data::{FontAtlas2d, GlyphResidencyCache, Text2d, Text2dAnchor},
    ui::{FontFace, Ui, UiDocument},
};

#[derive(Resource)]
pub(super) struct GateSign(Handle<FontAtlas2d>);

impl GateSign {
    pub(super) fn label(&self) -> Text2d {
        Text2d {
            font: Some(self.0),
            font_size: 7.,
            anchor: Text2dAnchor::Center,
            color: Color::rgb(0.45, 0.97, 0.91),
            layer: 4,
            ..Text2d::new("EXIT")
        }
    }
}

// Each page holds two 5x7 glyphs, high bit first. The descriptor uses the alpha plane.
const SIGN_PAGES: [[u16; 7]; 2] = [
    [
        0b11111_10001,
        0b10000_10001,
        0b10000_01010,
        0b11110_00100,
        0b10000_01010,
        0b10000_10001,
        0b11111_10001,
    ],
    [
        0b11111_11111,
        0b00100_00100,
        0b00100_00100,
        0b00100_00100,
        0b00100_00100,
        0b00100_00100,
        0b11111_00100,
    ],
];

fn glyph_budget(budget: RenderMemoryBudget) -> u64 {
    // Reserve at most 1/32 of sampled images for dynamic glyphs, capped at 32 MiB.
    (budget.resolved_sampled_image_budget_bytes() / 32).min(32 << 20)
}

#[derive(Resource)]
struct GlyphBudget(u64);

// Adapter selection and device recovery can both change the effective budget.
// The store has a fixed limit. Wait for the last submission to retire before
// replacing it, so a store switch never cancels a live encoder lease.
pub(super) fn sync_budget(world: &mut World) {
    let bytes = glyph_budget(RenderMemoryBudget::effective(world));
    if world
        .get_resource::<GlyphBudget>()
        .is_some_and(|old| old.0 == bytes)
        || world
            .get_resource::<GlyphResidencyCache>()
            .is_some_and(|cache| cache.metrics().active_submissions != 0)
    {
        return;
    }
    world.insert_resource(GlyphResidencyCache::new(bytes));
    world.insert_resource(GlyphBudget(bytes));
}

pub(super) fn install_world_text(world: &mut World) -> Result<(), Box<dyn Error>> {
    sync_budget(world);
    let metrics = parse_bmfont(include_bytes!("gate.fnt"))?;
    let mut pages = Vec::new();
    for rows in SIGN_PAGES {
        let pixels = rows
            .into_iter()
            .flat_map(|row| {
                (0..10).rev().flat_map(move |bit| {
                    let alpha = if row & (1 << bit) == 0 { 0 } else { 255 };
                    [255, 255, 255, alpha]
                })
            })
            .collect();
        let image = ImageAsset::new(
            ImageExtent::new(10, 7),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )?;
        pages.push(add_asset(world, image)?);
    }
    let mut atlas = FontAtlas2d::from_bmfont(&metrics, &pages, SamplerDescriptor::NEAREST_CLAMP)?;
    atlas.dynamic = true;
    let handle = add_asset(world, atlas)?;
    world.insert_resource(GateSign(handle));
    Ok(())
}

const NOTO_SANS_SC: &str = "01a22230-3d82-7536-8a37-4e8ec96f2a2a";
const NOTO_SANS_JP: &str = "01a22230-3d82-77bd-8de0-f8c9eb11fe67";

#[derive(Resource)]
struct CallsignFonts(Vec<FontFace>);

pub(super) fn install(world: &mut World) -> Result<(), Box<dyn Error>> {
    let mut fallbacks = Vec::with_capacity(2);
    for id in [NOTO_SANS_SC, NOTO_SANS_JP] {
        let handle = load_asset_sync::<FontFace>(world, id.parse()?)?;
        let face = world
            .get_resource::<Assets<FontFace>>()
            .and_then(|fonts| fonts.get(handle))
            .ok_or_else(|| format!("Night Relay fallback font {id} is not resident"))?;
        fallbacks.push(face.clone());
    }
    world.insert_resource(CallsignFonts(fallbacks));
    Ok(())
}

pub(super) fn register(world: &World, document: &mut UiDocument) {
    if let Some(fallbacks) = world.get_resource::<CallsignFonts>() {
        for face in &fallbacks.0 {
            document.register_font_face(face);
        }
    }
}

pub(super) fn register_hud(world: &mut World) {
    let id = world.resource::<super::hud::HudState>().id();
    let Some(fallbacks) = world
        .get_resource::<CallsignFonts>()
        .map(|fonts| fonts.0.clone())
    else {
        return;
    };
    let mut ui = world.non_send_mut::<Ui>();
    if let Some(mut document) = ui.document_mut(id) {
        for face in &fallbacks {
            document.register_font_face(face);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod delivery;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{fs, path::Path, sync::Arc};

    use nara::{
        app::App,
        asset::{AssetAppExt, AssetPlugin, RuntimeAssetSource},
        input::InputPlugin,
        ui::{FretHostBindings, UiPlugin, UiValue, core::layout::ViewportMetrics},
    };
    use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak};

    use super::*;

    #[test]
    fn cooked_callsign_fonts_shape_chinese_and_japanese_in_fret() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let sc = fs::read(project.join("assets/fonts/NotoSansSC-Callsign.otf")).unwrap();
        let jp = fs::read(project.join("assets/fonts/NotoSansJP-Callsign.otf")).unwrap();
        assert!(sc.len() + jp.len() < 100_000);
        let fonts = [(NOTO_SANS_SC, sc.as_slice()), (NOTO_SANS_JP, jp.as_slice())];
        let entries = fonts.map(|(id, bytes)| {
            NpakInput::new(
                id.parse().unwrap(),
                NpakEntryKind::Font,
                bytes,
                NpakCompression::Lz4,
            )
        });
        let archive = NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap();
        let cooked = load_faces(RuntimeAssetSource::from_npak_archive(Arc::new(archive)));
        #[cfg(feature = "source")]
        {
            let source =
                load_faces(RuntimeAssetSource::from_project_dir(project, "assets").unwrap());
            let cooked_ids: Vec<_> = cooked.iter().map(FontFace::id).collect();
            let source_ids: Vec<_> = source.iter().map(FontFace::id).collect();
            assert_eq!(cooked_ids, source_ids);
        }
        let families: Vec<_> = cooked.iter().map(FontFace::family_name).collect();
        assert_eq!(families, ["Noto Sans SC", "Noto Sans JP"]);

        for (sample, expected_font) in [("夜间中继", &sc), ("ひらがなカタカナ", &jp), ("𠮷", &jp)]
        {
            assert_callsign_glyphs(&cooked, sample, expected_font);
        }
    }

    pub(super) fn assert_callsign_glyphs(cooked: &[FontFace], sample: &str, expected_font: &[u8]) {
        // Rebuild with the nara_ui example `rebuild_fretb -- --write`.
        let mut document = UiDocument::from_fretb_with_bindings(
            include_bytes!("fonts.fretb"),
            "Test",
            FretHostBindings {
                externs: vec!["sample".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let data = document.data_mut();
        let path = data.path("sample");
        assert!(data.set(path, UiValue::Str(sample.into())));
        for face in cooked {
            document.register_font_face(face);
        }
        document
            .prepare(ViewportMetrics::new([360.0, 120.0]), 1.0, 0.0)
            .unwrap();
        let glyphs = document.draw_list().glyphs();
        assert_eq!(glyphs.len(), sample.chars().count());
        for glyph in glyphs {
            assert_ne!(glyph.key.glyph_id, 0, "{sample}");
            assert_eq!(
                document.font(glyph.key.font_id).unwrap().data,
                expected_font,
                "{sample}"
            );
        }
    }

    fn load_faces(source: RuntimeAssetSource) -> Vec<FontFace> {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        app.set_asset_source(source).unwrap();
        install(app.world_mut().unwrap()).unwrap();
        app.world().resource::<CallsignFonts>().0.clone()
    }
}
