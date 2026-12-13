use super::*;

#[test]
fn only_ui_shader_suffixes_are_fret_resources() {
    for path in ["effects/pulse.ui.wgsl", "effects/pulse.UI.WESL"] {
        assert_eq!(
            referenced_kind(path).unwrap(),
            Some(NpakEntryKind::FretShader)
        );
    }
    for path in ["effects/pulse.wgsl", "effects/pulse.wesl"] {
        assert!(referenced_kind(path).is_err());
    }
}
