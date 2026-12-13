use std::fs;

use crate::source::SourceDirectory;

#[test]
fn read_dir_spans_multiple_nt_buffers_and_rescans_the_same_handle() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = Vec::new();
    for index in 0..220 {
        let name = format!("entry_{index:03}_long_filename_to_exceed_nt_directory_buffer.txt");
        fs::write(dir.path().join(&name), b"x").unwrap();
        expected.push(name);
    }
    expected.sort();

    let mut source = SourceDirectory::open_root(dir.path()).unwrap();
    for pass in 0..2 {
        let mut names: Vec<_> = source
            .read_dir()
            .unwrap()
            .into_iter()
            .map(|entry| {
                assert!(!entry.is_dir);
                entry.name.into_string().unwrap()
            })
            .collect();
        names.sort();
        assert_eq!(names, expected, "pass {pass}");
    }
}
