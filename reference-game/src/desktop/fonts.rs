use std::error::Error;

use nara::{
    asset::{Assets, load_asset_sync},
    ecs::World,
    ui::{FontFace, set_ui_fallback_fonts},
};

const NOTO_SANS_SC: &str = "01a22230-3d82-7536-8a37-4e8ec96f2a2a";
const NOTO_SANS_JP: &str = "01a22230-3d82-77bd-8de0-f8c9eb11fe67";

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
    set_ui_fallback_fonts(world, fallbacks)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, sync::Arc};

    use nara::{
        app::App,
        asset::{AssetAppExt, AssetPlugin, RuntimeAssetSource},
        input::InputPlugin,
        ui::{
            UiPlugin,
            presentation::ui_font_faces,
            text::{TextEngine, TextLayoutRequest, TextLimits},
        },
    };
    use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak};

    use super::*;

    #[test]
    fn cooked_callsign_fonts_shape_and_rasterize_chinese_and_japanese() {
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
        assert_eq!(families, ["Fira Sans", "Noto Sans SC", "Noto Sans JP"]);

        let sc = cooked[1].id();
        let jp = cooked[2].id();
        let mut engine = TextEngine::with_fonts(cooked, TextLimits::default()).unwrap();
        for (sample, expected_face) in [
            ("夜间中继", Some(sc)),
            ("ひらがなカタカナ", Some(jp)),
            ("𠮷", Some(jp)),
        ] {
            let request = TextLayoutRequest::new(sample, 24.0).unwrap();
            let layout = engine.layout(&request).unwrap();
            assert!(
                layout.diagnostics().is_empty(),
                "unexpected diagnostics for {sample} ({:?})",
                layout.diagnostics()
            );
            assert_eq!(layout.glyphs().len(), sample.chars().count());
            for glyph in layout.glyphs() {
                let key = glyph.key();
                assert_ne!(key.glyph_id(), 0, "{sample}");
                if let Some(face) = expected_face {
                    assert_eq!(key.face_id(), face, "{sample}");
                }
                let raster = engine.rasterize(key).unwrap();
                assert!(raster.mask().iter().any(|&alpha| alpha != 0), "{sample}");
            }
        }
    }

    fn load_faces(source: RuntimeAssetSource) -> Vec<FontFace> {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin::default()))
            .unwrap();
        app.set_asset_source(source).unwrap();
        install(app.world_mut().unwrap()).unwrap();
        ui_font_faces(app.world()).unwrap().to_vec()
    }
}
