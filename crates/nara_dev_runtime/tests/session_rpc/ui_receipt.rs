use super::*;

#[test]
fn consumed_click_with_a_publication_error_rejects_the_semantic_input() {
    let mut doc =
        nara_ui::UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), "PanelButton")
            .unwrap();
    doc.prepare_for_inspection(320., 200., 1.).unwrap();
    let mut ui = Ui::default();
    let id = ui.mount_overlay(doc);
    let mut receipt = dispatch_synthetic_click(&mut ui, id, [50., 50.], 1., None).unwrap();
    assert!(receipt.consumed);
    receipt.error = Some("failed to publish actions".into());
    assert_eq!(
        accepted_click(receipt),
        Err("failed to publish actions".into())
    );
}
