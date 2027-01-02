use super::*;

#[test]
fn export_guards_destination_and_trust_before_running_cargo() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("existing");
    fs::create_dir(&output).unwrap();
    let present = output.join("present.txt");
    fs::write(&present, "keep me").unwrap();
    let export = |target, trust| {
        export_project_for_target(
            temp.path(),
            &output,
            nara_cook::delivery::ExportOptions {
                target: Some(target),
                ..Default::default()
            },
            trust,
            || false,
            |_| panic!("unexpected build"),
        )
    };
    for target in [
        ExportTarget::Host,
        #[cfg(feature = "web-export")]
        ExportTarget::Web,
    ] {
        assert!(matches!(
            export(target, ProjectTrust::Untrusted).unwrap_err(),
            DeliveryError::UntrustedProject
        ));
        assert!(matches!(
            export(target, ProjectTrust::Trusted).unwrap_err(),
            DeliveryError::DestinationExists(_)
        ));
    }
    assert_eq!(fs::read_to_string(present).unwrap(), "keep me");
    let cancelled = temp.path().join("cancelled");
    assert!(
        export_project_for_target(
            temp.path(),
            &cancelled,
            nara_cook::delivery::ExportOptions {
                #[cfg(feature = "web-export")]
                target: Some(ExportTarget::Web),
                ..Default::default()
            },
            ProjectTrust::Trusted,
            || true,
            |_| panic!("unexpected build"),
        )
        .unwrap_err()
        .is_interrupted()
    );
    assert!(!cancelled.exists());
    assert!(
        cook_project(temp.path(), ProjectTrust::Untrusted, || true, |_| {})
            .unwrap_err()
            .is_interrupted()
    );
}

#[cfg(feature = "web-export")]
#[test]
fn web_export_rejects_invalid_static_configuration_before_running_tools() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let output = project.join("exported");
    let static_dir = project.join("static");
    let manifest = project.join("nara.toml");
    fs::create_dir(&static_dir).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let export = |delivery: &str| {
        fs::write(
            &manifest,
            format!("[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\n{delivery}\n"),
        )
        .unwrap();
        let error = export_project_for_target(
            project,
            &output,
            nara_cook::delivery::ExportOptions {
                target: Some(ExportTarget::Web),
                ..Default::default()
            },
            ProjectTrust::Trusted,
            || false,
            |_| panic!("invalid static configuration must fail before tools run"),
        )
        .unwrap_err();
        assert!(!output.exists());
        error
    };
    for directory in [
        "",
        "../escape",
        "web/../escape",
        "/absolute",
        "C:/absolute",
        "web/.private",
    ] {
        assert!(
            export(&format!("web_static_dir = '{directory}'"))
                .to_string()
                .contains("web_static_dir")
        );
    }
    for module in [
        "../escape.js",
        "https://example.com/guest.js",
        "//example.com/guest.js",
        "./my guest.js",
        "./scripts/%2e%2e/boot.js",
    ] {
        assert!(
            export(&format!(
                "web_static_dir = 'static'\nweb_boot_module = '{module}'"
            ))
            .to_string()
            .contains("web_boot_module")
        );
    }
    assert!(matches!(
        export("web_boot_module = './guest.js'"),
        DeliveryError::WebBootRequiresStaticDir
    ));
    assert!(
        matches!(export("web_static_dir = 'static'\nweb_boot_module = './guest.js'"), DeliveryError::MissingWebBootModule(module) if module == "./guest.js")
    );

    for reserved in [
        "Boot.JS",
        "INDEX.HTML",
        "game.npak",
        "Package.JSON",
        "SnIpPeTs",
    ] {
        let path = static_dir.join(reserved);
        if reserved == "SnIpPeTs" {
            fs::create_dir(&path).unwrap();
            fs::write(path.join("hook.js"), b"export {};").unwrap();
        } else {
            fs::write(&path, b"plugin file").unwrap();
        }
        let error = export("web_static_dir = 'static'");
        assert!(
            matches!(&error, DeliveryError::WebStatic { path, .. } if path.ends_with(reserved))
        );
        assert!(error.to_string().contains("reserved"), "{error}");
        if reserved != "SnIpPeTs" {
            fs::remove_file(path).unwrap();
        }
    }
}
