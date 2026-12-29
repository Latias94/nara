use nara_asset::image::{ImageAsset, ImageColorSpace, encode_rgba8_png};
use nara_cook::sprite_tools::*;
use nara_sprite_anim::SpriteAnimationSet;
use std::{fs, path::Path};

fn png(path: &Path, w: u32, h: u32, rgba: &[u8]) {
    fs::write(path, encode_rgba8_png(w, h, rgba).unwrap()).unwrap();
}

#[test]
fn slice_preview_is_canonical_and_preserves_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("tiles.png");
    png(&source, 6, 4, &[255; 96]);
    let output = dir.path().join("nested/sheet.flipbook.ron");
    let mut request = SpriteSliceRequest {
        source,
        output: output.clone(),
        mode: SpriteSliceMode::Grid { cols: 3, rows: 2 },
        dry_run: true,
        overwrite: false,
    };
    let preview = sprite_slice(&request).unwrap();
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(preview.frames.len(), 6);
    assert_eq!(preview.frames[3].pixel_rect, [0, 2, 2, 2]);
    let frame = &preview.frames[0];
    assert_eq!(frame.uv_rect, [0., 0., 1. / 3., 0.5]);
    assert_eq!(frame.y_up_uv_min, [0., 0.5]);
    assert_eq!(frame.y_up_uv_max, [1. / 3., 1.]);
    assert_eq!(frame.anchor_y_up, [1. / 6., 0.75]);
    let set = SpriteAnimationSet::from_ron(&preview.flipbook_ron).unwrap();
    assert_eq!(set.get("default").unwrap().frames().len(), 6);
    assert_eq!(set.to_ron().unwrap(), preview.flipbook_ron);
    request.mode = SpriteSliceMode::CellSize {
        width: 2,
        height: 2,
    };
    request.dry_run = false;
    assert_eq!(sprite_slice(&request).unwrap(), preview);
    assert_eq!(fs::read_to_string(&output).unwrap(), preview.flipbook_ron);
    fs::write(&output, "sentinel").unwrap();
    assert!(sprite_slice(&request).is_err());
    assert_eq!(fs::read_to_string(&output).unwrap(), "sentinel");
    request.overwrite = true;
    sprite_slice(&request).unwrap();
    assert_eq!(fs::read_to_string(output).unwrap(), preview.flipbook_ron);
    request.mode = SpriteSliceMode::Grid {
        cols: u32::MAX,
        rows: 2,
    };
    assert!(sprite_slice(&request).is_err());
}

#[test]
fn islands_count_visible_pixels_and_sort_top_to_bottom() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("islands.png");
    let mut pixels = [0; 6 * 5 * 4];
    for i in [3, 4, 9, 11, 18, 19, 20] {
        pixels[4 * i + 3] = 255;
    }
    pixels[4 * 10 + 3] = 20;
    png(&source, 6, 5, &pixels);
    let request = SpriteSliceRequest {
        source,
        output: dir.path().join("sheet.flipbook.ron"),
        mode: SpriteSliceMode::AlphaIslands {
            alpha_threshold: 20,
            min_pixels: 3,
        },
        dry_run: true,
        overwrite: false,
    };
    let report = sprite_slice(&request).unwrap();
    assert_eq!(
        report
            .frames
            .iter()
            .map(|f| f.pixel_rect)
            .collect::<Vec<_>>(),
        [[3, 0, 2, 2], [0, 3, 3, 1]]
    );
    assert!(!request.output.exists());
}

fn atlas_request(root: &Path) -> SpriteAtlasRequest {
    let source_dir = root.join("src");
    fs::create_dir(&source_dir).unwrap();
    SpriteAtlasRequest {
        source_dir,
        output_dir: root.join("out"),
        stem: "hero".into(),
        dry_run: true,
        ..Default::default()
    }
}

#[test]
fn atlas_cross_page_layers_round_trip_at_identical_coordinates() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = atlas_request(dir.path());
    req.max_page_size = 16;
    fs::create_dir(req.source_dir.join("sub")).unwrap();
    let names = ["a", "sub/b", "z"];
    for (i, name) in names.iter().enumerate().rev() {
        for (channel, tag) in [
            ("", 10),
            ("_normal", 20),
            ("_emissive", 30),
            ("_roughness", 40),
        ] {
            let pixels: Vec<_> = (0..100).flat_map(|k| [tag + i as u8, k, 64, 255]).collect();
            png(
                &req.source_dir.join(format!("{name}{channel}.png")),
                10,
                10,
                &pixels,
            );
        }
    }
    let preview = sprite_atlas(&req).unwrap();
    assert!(!req.output_dir.exists());
    assert_eq!(preview.pages.len(), 3);
    assert_eq!(preview.frames.len(), 3);
    req.dry_run = false;
    let report = sprite_atlas(&req).unwrap();
    assert_eq!(report, preview);
    let manifest = fs::read_to_string(req.output_dir.join("hero.json")).unwrap();
    assert_eq!(manifest, report.manifest);
    let data: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    for (i, f) in report.frames.iter().enumerate() {
        assert_eq!(f.name, names[i]);
        assert!(!f.rotated);
        let [x, y, w, h] = f.pixel_rect;
        let [pw, ph] = report.pages[f.page_index].map(|v| v as f32);
        assert_eq!(f.y_up_uv_min, [x as f32 / pw, 1. - (y + h) as f32 / ph]);
        assert_eq!(f.y_up_uv_max, [(x + w) as f32 / pw, 1. - y as f32 / ph]);
        assert_eq!((w, h), (10, 10));
        for (channel, suffix, tag) in [
            ("albedo", "", 10),
            ("normal", "_normal", 20),
            ("emissive", "_emissive", 30),
            ("orm", "_orm", 40),
        ] {
            let file = format!("hero_page{}{suffix}.png", f.page_index);
            assert_eq!(data["layers"][channel][f.page_index], file);
            let image = ImageAsset::from_png(
                &fs::read(req.output_dir.join(file)).unwrap(),
                ImageColorSpace::Srgb,
            )
            .unwrap();
            for k in 0..100 {
                let index = (((y + k / 10) * image.extent().width + x + k % 10) * 4) as usize;
                let expected = if channel == "orm" {
                    [255, tag + i as u8, 0, 255]
                } else {
                    [tag + i as u8, k as u8, 64, 255]
                };
                assert_eq!(&image.pixels()[index..index + 4], &expected);
            }
        }
    }
    assert!(sprite_atlas(&req).is_err());
    req.overwrite = true;
    assert_eq!(sprite_atlas(&req).unwrap(), report);
}

#[test]
fn atlas_hygiene_distinguishes_clean_edges_and_reports_size_failures() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = atlas_request(dir.path());
    req.max_page_size = 8192;
    req.padding = 1;
    req.extrude = 1;
    req.allow_rotation = true;
    png(
        &req.source_dir.join("dirty.png"),
        2,
        1,
        &[0, 0, 0, 0, 255, 0, 0, 255],
    );
    png(
        &req.source_dir.join("clean.png"),
        2,
        1,
        &[255, 0, 0, 0, 255, 0, 0, 255],
    );
    png(&req.source_dir.join("dirty_normal.png"), 1, 1, &[255; 4]);
    let report = sprite_atlas(&req).unwrap();
    for rule in [
        "insufficient_padding",
        "alpha_bleed_risk",
        "low_occupancy",
        "oversized_page",
        "companion_dimension_mismatch",
    ] {
        let matches: Vec<_> = report
            .hygiene
            .iter()
            .filter(|i| i.code == format!("nara.atlas.{rule}"))
            .collect();
        assert_eq!(matches.len(), 1, "{rule}: {:?}", report.hygiene);
        assert_eq!(matches[0].severity, "warning");
        if rule == "alpha_bleed_risk" {
            assert_eq!(matches[0].sprite_or_page, "dirty");
        }
    }
    req.max_page_size = 1;
    let SpriteToolError::Oversized(issue) = sprite_atlas(&req).unwrap_err() else {
        panic!()
    };
    assert_eq!(issue.code, "nara.atlas.oversized_page");
    assert_eq!(issue.severity, "error");
    assert!(!req.output_dir.exists());
}

#[test]
fn slice_rejects_invalid_outputs_in_preview_and_write_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source.png");
    png(&source, 1, 1, &[255; 4]);
    for output in [source.clone(), tmp.path().join("wrong.ron")] {
        for dry_run in [true, false] {
            let req = SpriteSliceRequest {
                source: source.clone(),
                output: output.clone(),
                dry_run,
                overwrite: true,
                mode: SpriteSliceMode::Grid { cols: 1, rows: 1 },
            };
            assert!(matches!(
                sprite_slice(&req),
                Err(SpriteToolError::InvalidRequest(_))
            ));
        }
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn same_directory_skips_only_manifest_pages_and_reports_orphan_maps() {
    let tmp = tempfile::tempdir().unwrap();
    let mut req = atlas_request(tmp.path());
    req.stem = "atlas".into();
    req.output_dir = req.source_dir.clone();
    req.dry_run = false;
    fs::create_dir(req.source_dir.join("atlas_page")).unwrap();
    let names = ["atlas_page/hero", "atlas_page_background", "atlas_pageant"];
    for name in names {
        png(&req.source_dir.join(format!("{name}.png")), 1, 1, &[255; 4]);
    }
    let roles = ["normal", "emissive", "orm", "roughness"];
    for role in roles {
        png(
            &req.source_dir.join(format!("lost_{role}.png")),
            1,
            1,
            &[255; 4],
        );
    }
    let first = sprite_atlas(&req).unwrap();
    assert_eq!(
        first
            .frames
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        names
    );
    let orphan = first
        .hygiene
        .iter()
        .find(|i| i.code == "nara.atlas.orphan_companion")
        .unwrap();
    assert_eq!(orphan.severity, "warning");
    assert_eq!(orphan.sprite_or_page, "lost");
    for role in roles {
        assert!(orphan.message.contains(role));
    }
    req.overwrite = true;
    assert_eq!(sprite_atlas(&req).unwrap(), first);
}

#[test]
fn atlas_shrink_and_channel_removal_are_stable_across_repeated_overwrites() {
    for same_dir in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let mut req = atlas_request(tmp.path());
        if same_dir {
            req.output_dir = req.source_dir.clone();
        }
        req.max_page_size = 8;
        req.padding = 0;
        req.extrude = 0;
        req.dry_run = false;
        req.overwrite = true;
        for (i, name) in ["a.png", "b.png", "a_normal.png", "b_normal.png"]
            .iter()
            .enumerate()
        {
            png(&req.source_dir.join(name), 8, 8, &[i as u8 + 1; 256]);
        }
        let first = sprite_atlas(&req).unwrap();
        assert_eq!(first.pages.len(), 2);
        assert_eq!(sprite_atlas(&req).unwrap(), first);
        for name in ["b.png", "b_normal.png"] {
            fs::remove_file(req.source_dir.join(name)).unwrap();
        }
        req.dry_run = true;
        let preview = sprite_atlas(&req).unwrap();
        assert!(req.output_dir.join("hero_page1.png").exists());
        req.dry_run = false;
        let shrunk = sprite_atlas(&req).unwrap();
        assert_eq!(shrunk, preview);
        assert_eq!(shrunk.pages.len(), 1);
        assert_eq!(shrunk.frames.len(), 1);
        assert!(!req.output_dir.join("hero_page1.png").exists());
        assert!(!req.output_dir.join("hero_page1_normal.png").exists());
        assert_eq!(sprite_atlas(&req).unwrap(), shrunk);
        assert!(req.output_dir.join("hero_page0_normal.png").exists());
        fs::remove_file(req.source_dir.join("a_normal.png")).unwrap();
        let bare = sprite_atlas(&req).unwrap();
        assert!(!req.output_dir.join("hero_page0_normal.png").exists());
        assert_eq!(sprite_atlas(&req).unwrap(), bare);
        assert!(fs::read_dir(&req.output_dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".nara-sprite-")
        }));
    }
}

#[test]
fn atlas_never_overwrites_source_pages_or_companions() {
    for filename in ["atlas_page0.png", "atlas_page0_normal.png"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut req = atlas_request(tmp.path());
        req.stem = "atlas".into();
        req.output_dir = req.source_dir.clone();
        req.overwrite = true;
        for name in ["hero.png", "hero_normal.png", filename] {
            png(&req.source_dir.join(name), 1, 1, &[255; 4]);
        }
        let original = fs::read(req.source_dir.join(filename)).unwrap();
        fs::write(
            req.source_dir.join("atlas.json"),
            r#"{"layers":{"albedo":["atlas_page0.png"]}}"#,
        )
        .unwrap();
        for dry_run in [true, false] {
            req.dry_run = dry_run;
            assert!(matches!(
                sprite_atlas(&req),
                Err(SpriteToolError::InvalidRequest(_))
            ));
            assert_eq!(fs::read(req.source_dir.join(filename)).unwrap(), original);
        }
    }
}

#[test]
fn rotated_rectangle_preserves_pixel_orientation_in_every_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let mut req = atlas_request(tmp.path());
    req.allow_rotation = true;
    req.dry_run = false;
    req.max_page_size = 8;
    req.padding = 0;
    req.extrude = 0;
    let channels = [("", 10), ("_normal", 20), ("_emissive", 30), ("_orm", 40)];
    // This exact tiling needs one clockwise turn to fit a single square page.
    for (name, w, h) in [("wide", 8, 5), ("tall", 3, 8)] {
        for (suffix, tag) in channels {
            let rgba: Vec<_> = (0..h)
                .flat_map(|y| (0..w).map(move |x| [tag, x as u8, y as u8, 255]))
                .flatten()
                .collect();
            png(
                &req.source_dir.join(format!("{name}{suffix}.png")),
                w,
                h,
                &rgba,
            );
        }
    }
    let report = sprite_atlas(&req).unwrap();
    assert_eq!(report.pages, [[8, 8]]);
    assert_eq!(report.frames.iter().filter(|f| f.rotated).count(), 1);
    for f in report.frames {
        let (width, height) = if f.name == "wide" { (8, 5) } else { (3, 8) };
        let [x, y, w, h] = f.pixel_rect;
        assert_eq!(
            (w, h),
            if f.rotated {
                (height, width)
            } else {
                (width, height)
            }
        );
        assert!(x + w <= 8 && y + h <= 8);
        let [l, t, r, b] = [x, y, x + w, y + h].map(|v| v as f32 / 8.);
        assert_eq!(f.uv_rect, [l, t, r, b]);
        assert_eq!(f.y_up_uv_min, [l, 1. - b]);
        assert_eq!(f.y_up_uv_max, [r, 1. - t]);
        assert_eq!(f.anchor_y_up, [(l + r) / 2., 1. - (t + b) / 2.]);
        for (suffix, tag) in channels {
            let bytes = fs::read(req.output_dir.join(format!("hero_page0{suffix}.png"))).unwrap();
            let image = ImageAsset::from_png(&bytes, ImageColorSpace::Srgb).unwrap();
            for sy in 0..height {
                for sx in 0..width {
                    let (dx, dy) = if f.rotated {
                        (height - 1 - sy, sx)
                    } else {
                        (sx, sy)
                    };
                    let i = (((y + dy) * 8 + x + dx) * 4) as usize;
                    assert_eq!(
                        &image.pixels()[i..i + 4],
                        &[tag, sx as u8, sy as u8, 255],
                        "{} {suffix} at {sx},{sy}",
                        f.name
                    );
                }
            }
        }
    }
}

#[test]
fn atlas_preflights_all_channels_including_shadowed_roughness_before_decoding() {
    let tmp = tempfile::tempdir().unwrap();
    let req = atlas_request(tmp.path());
    // Nine individually legal 64 MiB images. Decoding even the first would
    // instead hit the default 2048 page limit before the cumulative check.
    let bytes = encode_rgba8_png(4096, 4096, &vec![0; 4096 * 4096 * 4]).unwrap();
    for name in [
        "a",
        "a_normal",
        "a_emissive",
        "a_orm",
        "a_roughness",
        "b",
        "b_normal",
        "b_emissive",
        "b_orm",
    ] {
        fs::write(req.source_dir.join(format!("{name}.png")), &bytes).unwrap();
    }
    assert!(
        matches!(sprite_atlas(&req), Err(SpriteToolError::Oversized(issue)) if issue.code=="nara.atlas.decoded_budget")
    );
}

#[test]
fn same_directory_recovery_precedes_bounded_manifest_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let mut req = atlas_request(tmp.path());
    req.output_dir = req.source_dir.clone();
    req.dry_run = false;
    req.overwrite = true;
    png(&req.source_dir.join("tile.png"), 1, 1, &[255; 4]);
    let expected = sprite_atlas(&req).unwrap();
    let plan = req.source_dir.join(".nara-sprite-plan");
    fs::File::create(&plan).unwrap().set_len(128 << 20).unwrap();
    assert!(matches!(
        sprite_atlas(&req),
        Err(SpriteToolError::Oversized(_))
    ));
    fs::write(&plan, r#"{"sprite_targets":["hero.json"]}"#).unwrap();
    assert_eq!(sprite_atlas(&req).unwrap(), expected);
    assert!(!plan.exists());
    fs::File::create(req.source_dir.join("hero.json"))
        .unwrap()
        .set_len(128 << 20)
        .unwrap();
    assert!(matches!(
        sprite_atlas(&req),
        Err(SpriteToolError::Oversized(_))
    ));
}

#[test]
fn atlas_skips_nested_output_and_rejects_linked_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut req = atlas_request(tmp.path());
    req.output_dir = req.source_dir.join("nested");
    fs::create_dir(&req.output_dir).unwrap();
    png(&req.source_dir.join("tile.png"), 1, 1, &[255; 4]);
    png(&req.output_dir.join("other.png"), 1, 1, &[255; 4]);
    assert_eq!(sprite_atlas(&req).unwrap().frames.len(), 1);
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd.exe")
            .current_dir(&req.source_dir)
            .args(["/D", "/C", "mklink", "/J", "linked", "nested"])
            .output()
            .unwrap()
            .status
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        req.output_dir.join("other.png"),
        req.source_dir.join("linked.png"),
    )
    .unwrap();
    assert!(matches!(sprite_atlas(&req), Err(SpriteToolError::Io(_))));
}

#[cfg(windows)]
#[test]
fn atlas_rejects_a_symlinked_source_png() {
    let tmp = tempfile::tempdir().unwrap();
    let req = atlas_request(tmp.path());
    let outside = tmp.path().join("outside.png");
    png(&outside, 1, 1, &[255; 4]);
    match std::os::windows::fs::symlink_file(outside, req.source_dir.join("tile.png")) {
        Ok(()) => assert!(matches!(sprite_atlas(&req), Err(SpriteToolError::Io(_)))),
        Err(error) if error.raw_os_error() == Some(1314) => {} // No symlink privilege.
        Err(error) => panic!("{error}"),
    }
}
