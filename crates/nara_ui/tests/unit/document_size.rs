use nara_ui::UiDocument;

#[test]
fn ui_document_stays_pointer_sized_on_the_stack() {
    assert_eq!(
        std::mem::size_of::<UiDocument>(),
        std::mem::size_of::<usize>()
    );
}

#[test]
fn precompiled_document_mount_and_prepare_fit_the_windows_main_stack() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut document =
                UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
            document
                .prepare(
                    nara_ui::core::layout::ViewportMetrics::new([320.0, 240.0]),
                    1.0,
                    0.0,
                )
                .unwrap();
            assert!(
                document
                    .tree()
                    .find_by_key(document.root(), "panel")
                    .is_some()
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
