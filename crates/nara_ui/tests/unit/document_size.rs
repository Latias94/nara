use nara_ui::UiDocument;

#[test]
fn ui_document_stays_pointer_sized_on_the_stack() {
    assert_eq!(
        std::mem::size_of::<UiDocument>(),
        std::mem::size_of::<usize>()
    );
}
