use std::{error::Error, num::NonZeroU32};

use nara::{
    asset::{
        SegmentBudgetConfig,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::NonSendMut,
    input::{KeyCode, PromptFamily, PromptPart, ResolvedPrompt},
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::RenderReport,
    ui::{
        CjkLocale, DistanceFieldMode, GammaParams, PromptCatalog, UiGlyphCoveragePolicy,
        UiLanguageProfile, UiTextRenderSettings, WorldTextDensity,
    },
};

use super::{boot, canvas};

const SC: &[u8] = include_bytes!("NotoSansSC-Callsign.otf");
const JP: &[u8] = include_bytes!("NotoSansJP-Callsign.otf");
const FIRA: &[u8] = include_bytes!("FiraSans-Regular.ttf");
const INTER: &[u8] = include_bytes!("InterVariable.ttf");
const MONO: &[u8] = include_bytes!("JetBrainsMonoVariable.ttf");

#[derive(Resource)]
struct Panels {
    screen: UiId,
    world: UiId,
}

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function switch_requested() {
    const api = globalThis.__nara_e2e;
    if (!api?.switchLocale) return false;
    api.switchLocale = false;
    return true;
}
export function report_budget(transfer, decode, resident, staging) {
    globalThis.__nara_e2e?.fontBudget({transfer, decode, resident, staging});
}
export function report_panel(name, locale, namespace, revision, face_signature, glyphs, draws, rasters, deferred, pending, pressure) {
    globalThis.__nara_e2e?.fontPanel(name, {locale, namespace: String(namespace), revision: String(revision),
        face_signature, glyphs, draws, rasters, has_deferred_glyphs: deferred, pending, pressure});
}
"#)]
extern "C" {
    fn switch_requested() -> bool;
    fn report_budget(transfer: usize, decode: usize, resident: usize, staging: usize);
    fn report_panel(
        name: &str,
        locale: &str,
        namespace: u64,
        revision: u64,
        face_signature: &str,
        glyphs: usize,
        draws: u32,
        rasters: u32,
        deferred: bool,
        pending: u32,
        pressure: &str,
    );
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        let budget = SegmentBudgetConfig::wasm_standard();
        let mut app = boot::app_with_budget(DefaultPlugins::offscreen(), budget).await?;
        report_budget(
            budget.transfer_bytes,
            budget.input_decode_bytes,
            budget.resident_output_bytes,
            budget.gpu_staging_bytes,
        );
        let world = app.world_mut()?;
        // At z = 0 the camera projects 100 pixels per meter on the 720p canvas.
        world.spawn((
            Camera::pbr_3d()
                .with_clear_color(Color::rgb(0.006, 0.012, 0.024))
                .try_with_projection(CameraProjection::Perspective {
                    fov_y: 2.0 * 0.6_f32.atan(),
                    near: 0.1,
                    far: None,
                })?,
            Transform::from_xyz(0.0, 0.0, 6.0),
        ));
        let panels = mount(&mut world.non_send_mut::<Ui>())?;
        app.insert_resource(panels)?
            .add_systems(Update, switch_locale)?;
        canvas::start(
            app,
            canvas::Playback {
                title: "Night Relay",
                paired_frames: &[],
                grade: None,
                observe_frame: Some(observe),
            },
        )
        .await
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

fn apply_profile(doc: &mut UiDocument, locale: &str) -> Result<(), Box<dyn Error>> {
    let (primary, fallback) = match locale {
        "ja-JP" => ("Fira Sans", "Inter Variable"),
        "zh-Hans" => ("Inter Variable", "Fira Sans"),
        _ => return Err("unexpected fixture locale".into()),
    };
    // Bind the title explicitly so the generic sans stack cannot mask the switch.
    let data = doc.data_mut();
    let path = data.path("title_font");
    if !data.set(path, UiValue::Str(primary.into())) {
        return Err("failed to bind the title face".into());
    }
    doc.set_language_profile(
        UiLanguageProfile::new(locale)
            .font_family(primary)
            .fallback_font(fallback)
            .cjk_fallback_fonts(CjkLocale::Ja, ["Noto Sans JP", "Noto Sans SC"])
            .cjk_fallback_fonts(CjkLocale::ZhHans, ["Noto Sans SC", "Noto Sans JP"]),
    )?;
    Ok(())
}

fn mount(ui: &mut Ui) -> Result<Panels, Box<dyn Error>> {
    let image = include_bytes!(concat!(env!("OUT_DIR"), "/panels.fretb"));
    let mut hud = UiDocument::from_fretb(image, "Hud")?;
    let mut beacon = UiDocument::from_fretb(image, "Beacon")?;
    for bytes in [SC, JP, MONO, FIRA, INTER] {
        let face = FontFace::from_bytes(bytes.to_vec(), 0)?;
        hud.register_font_face(&face);
        beacon.register_font_face(&face);
    }
    for doc in [&mut hud, &mut beacon] {
        let data = doc.data_mut();
        let path = data.path("code_font");
        if !data.set(path, UiValue::Str("monospace".into())) {
            return Err("failed to bind the monospace stack".into());
        }
        apply_profile(doc, "ja-JP")?;
    }
    // Flush the authored text binding before replacing it with the inline keycap.
    hud.prepare_for_inspection(1280.0, 720.0, 1.0)?;
    let prompt = PromptCatalog::default()
        .with_font_size(14.0)
        .assemble(
            &ResolvedPrompt {
                revision: Default::default(),
                family: PromptFamily::KeyboardMouse,
                parts: vec![PromptPart::Key(KeyCode::Enter)],
                alternatives: vec![],
            },
            "Press ",
            " to confirm",
        )
        .ok_or("missing keycap")?;
    let node = hud
        .tree()
        .find_by_key(hud.root(), "confirm")
        .ok_or("missing prompt")?;
    hud.set_prompt(node, prompt)?;
    let screen = ui.mount_overlay(hud);
    let world = ui.mount(
        beacon,
        UiSurfaceMode::WorldSpace3d {
            transform: Mat4::from_translation(Vec3::X * 3.0),
            size_meters: Vec2::new(4.8, 3.0),
            resolution: Extent2d::new(480, 300).unwrap(),
            double_sided: false,
            depth_test: true,
        },
    );
    let screen_settings = UiTextRenderSettings {
        distance_field: DistanceFieldMode::Mtsdf,
        max_new_glyphs_per_prepare: NonZeroU32::MIN,
        coverage: UiGlyphCoveragePolicy {
            gamma: Some(GammaParams::from_gamma_and_contrast(1.8, 0.2)),
            ..Default::default()
        },
        ..Default::default()
    };
    let world_settings = UiTextRenderSettings {
        distance_field: DistanceFieldMode::Mtsdf,
        world_density: WorldTextDensity::Quantized {
            min: 1.0,
            max: 2.0,
            hysteresis: 0.1,
        },
        coverage: UiGlyphCoveragePolicy::default(),
        ..Default::default()
    };
    if !ui.set_text_render_settings(screen, screen_settings)
        || !ui.set_text_render_settings(world, world_settings)
        || !ui.queue_glyph_prewarm(screen, NonZeroU32::MIN)
    {
        return Err("failed to configure UI text".into());
    }
    Ok(Panels { screen, world })
}

fn switch_locale(panels: Res<Panels>, mut ui: NonSendMut<Ui>) {
    if switch_requested() {
        for id in [panels.screen, panels.world] {
            apply_profile(&mut ui.document_mut(id).expect("mounted panel"), "zh-Hans")
                .expect("valid locale");
        }
    }
}

fn observe(world: &World, _: &RenderReport, _: RenderFrameTarget) -> Result<(), Box<dyn Error>> {
    let panels = world.resource::<Panels>();
    let ui = world.non_send::<Ui>();
    for (name, id) in [("screen", panels.screen), ("world", panels.world)] {
        let work = ui.work(id).ok_or("missing surface work")?;
        let doc = ui.document(id).ok_or("missing panel")?;
        let list = doc.draw_list();
        let locale = &doc.language_profile().ok_or("missing locale")?.locale;
        // The title is the only 40px run. Use relative size across surface densities.
        let title = list
            .glyphs()
            .iter()
            .max_by_key(|g| g.key.size_px_q4)
            .ok_or("missing title")?;
        let face = doc.font(title.key.font_id).ok_or("unresolved title font")?;
        let face_signature = if face.data == FIRA {
            "Fira Sans"
        } else if face.data == INTER {
            "Inter Variable"
        } else {
            return Err(format!("unexpected title face on {name}").into());
        };
        if !work.has_deferred_glyphs {
            let mut faces = [false; 3];
            for glyph in list.glyphs() {
                if glyph.key.size_px_q4 == title.key.size_px_q4
                    && glyph.key.font_id != title.key.font_id
                {
                    return Err(format!("mixed title faces on {name}").into());
                }
                if glyph.key.glyph_id == 0 {
                    return Err(format!("missing glyph on {name}").into());
                }
                let font = doc.font(glyph.key.font_id).ok_or("unresolved font")?;
                for (used, bytes) in faces.iter_mut().zip([SC, JP, MONO]) {
                    *used = *used || font.data == bytes;
                }
            }
            if !faces.iter().all(|used| *used) {
                return Err(format!(
                    "{name} {locale} expected SC, JP and mono faces, got {faces:?}"
                )
                .into());
            }
        }
        report_panel(
            name,
            locale,
            list.font_scope().namespace,
            list.cache_key().revision,
            face_signature,
            work.glyphs,
            work.draw_calls,
            work.atlas_rasterizations,
            work.has_deferred_glyphs,
            work.deferred_glyph_rasters,
            &format!("{:?}", work.glyph_atlas_pressure),
        );
    }
    Ok(())
}
