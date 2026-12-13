use super::*;

#[test]
fn globs_are_segment_aware_and_last_match_wins() {
    let rules = IgnoreRules::new(&AssetScanOptions {
        ignore_patterns: [
            "dir/*.ext",
            "**/tmp?.png",
            "*_wip.png",
            "raw/",
            "!**/raw/keep_wip.png",
            "*.blend",
        ]
        .map(str::to_owned)
        .into(),
    })
    .unwrap();
    for path in [
        "dir/something.ext",
        "tmpé.png",
        "a/b/tmp1.png",
        "a/idea_wip.png",
        "raw/a/else.png",
        "a/model.BLEND",
    ] {
        assert!(rules.matches(path, false), "{path}");
    }
    for path in [
        "a/dir/something.ext",
        "dir/a/b.ext",
        "tmp12.png",
        "raw/keep_wip.png",
        "a/raw/keep_wip.png",
    ] {
        assert!(!rules.matches(path, false), "{path}");
    }
}
