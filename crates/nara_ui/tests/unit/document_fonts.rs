use super::*;
use crate::{FontFace, Ui};

#[test]
fn global_and_document_font_ids_survive_ten_remounts_and_snapshots() {
    let mut ui = Ui::default();
    let mut document =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let local = FontFace::from_bytes(frame::FIRA_SANS.to_vec(), 0).unwrap();
    let global = FontFace::from_bytes(
        include_bytes!("../../../../reference-game/assets/fonts/NotoSansSC-Callsign.otf").to_vec(),
        0,
    )
    .unwrap();
    document.register_font_face(&local);
    document.register_font(Blob::new(local.shared_bytes()));
    ui.register_fallback_font(global.clone());
    let expected = [local.id(), global.id()];
    for _ in 0..10 {
        let id = ui.mount_overlay(document);
        document = ui.unmount(id).unwrap();
        for doc in [&document, &document.detached().unwrap()] {
            let ids: Vec<_> = doc
                .inner
                .registered_fonts
                .iter()
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(ids, expected);
        }
    }
}
