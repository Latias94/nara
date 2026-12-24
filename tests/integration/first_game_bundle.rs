#[test]
fn first_game_bundle_matches_its_source() {
    let source = include_str!("../../examples/first_game.fret").replace("\r\n", "\n");
    let module = nara_ui::parse_blueprint(&source)
        .unwrap()
        .compile(&[])
        .unwrap();
    assert_eq!(
        module.fretb_bytes(),
        Some(include_bytes!("../../examples/first_game.fretb").as_slice()),
    );
}
