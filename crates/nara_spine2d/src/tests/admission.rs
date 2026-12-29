use super::*;

const SIZELESS: &str = "ink.png\nink\nbounds: 0,0,4,4\n";

type Resolver = fn(&spine2d::AtlasPage) -> Option<SpinePageTextures>;

fn verify_admission(
    load: impl Fn(&str, LoadLimits, Resolver) -> Result<SpineAsset, SpineAssetError>,
) {
    let limits = LoadLimits {
        max_attachments: 2,
        runtime: spine2d::LoadLimits {
            max_attachments_per_skin: 1,
            max_animations: 1,
            max_timelines_per_animation: 1,
            max_frames_per_timeline: 2,
            max_vertices_per_attachment: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let data = load(ATLAS, limits, |_| Some(texture()))
        .unwrap()
        .data()
        .clone();
    let atlas = Arc::new(Atlas::parse(ATLAS).unwrap());
    let never_resolve: Resolver = |_| panic!("resolved an over-budget export");
    let mut cases = [limits; 5];
    cases[0].runtime.max_animations = 0;
    cases[1].runtime.max_timelines_per_animation = 0;
    cases[2].runtime.max_frames_per_timeline = 1;
    cases[3].runtime.max_vertices_per_attachment = 2;
    cases[4].max_attachments = 1;
    for (budget, expected) in cases.into_iter().zip([
        "max_animations",
        "max_timelines_per_animation",
        "max_frames_per_timeline",
        "max_vertices_per_attachment",
        "max_attachments",
    ]) {
        for result in [
            load(ATLAS, budget, never_resolve),
            SpineAsset::bind(data.clone(), atlas.clone(), budget, never_resolve),
        ] {
            assert!(
                matches!(result, Err(SpineAssetError::Runtime(
                spine2d::Error::LimitExceeded { limit, .. }
            )) if limit == expected),
                "{expected}: {result:?}"
            );
        }
    }

    let missing = Arc::new(Atlas::parse(SIZELESS).unwrap());
    let invalid: [Resolver; 3] = [
        |_| Some(texture()),
        |_| Some(texture().with_size(0, 8)),
        |_| Some(texture().with_size(8, 0)),
    ];
    for resolve in invalid {
        for result in [
            load(SIZELESS, limits, resolve),
            SpineAsset::bind(data.clone(), missing.clone(), limits, resolve),
        ] {
            assert!(
                matches!(result, Err(SpineAssetError::MissingPageSize { page: 0 })),
                "{result:?}"
            );
        }
    }
    let resolve: Resolver = |_| Some(texture().with_size(8, 8));
    for asset in [
        load(SIZELESS, limits, resolve).unwrap(),
        SpineAsset::bind(data, missing.clone(), limits, resolve).unwrap(),
    ] {
        let player = SpinePlayer::new(asset, SimClock::Virtual);
        let mut mesh = DynamicMesh2d::default();
        SpineRenderScratch::default()
            .sync(&player, &mut mesh)
            .unwrap();
        assert_eq!(mesh.draws.len(), 1);
        assert_eq!(mesh.vertices.len(), 3);
        assert!(mesh.vertices.iter().any(|v| v.uv == [0.5, 0.]));
        assert!(mesh.vertices.iter().any(|v| v.uv == [0., 0.5]));
    }
    assert_eq!(missing.pages()[0].width, 0);
}

#[cfg(feature = "binary")]
#[test]
fn binary_and_bind_share_limits_and_page_resolution() {
    let bytes = binary_export();
    verify_admission(|atlas, limits, resolve| {
        SpineAsset::from_binary(&bytes, atlas, limits, resolve)
    });
}

#[cfg(feature = "json")]
#[test]
fn json_and_bind_share_limits_and_page_resolution() {
    let export = r#"{
        "skeleton":{"spine":"4.3.00"},"bones":[{"name":"root"}],
        "slots":[{"name":"face","bone":"root","attachment":"ink"}],
        "skins":[
          {"name":"default","attachments":{"face":{"ink":{"type":"mesh","uvs":[0,0,1,0,0,1],"triangles":[0,1,2],"vertices":[0,0,4,0,0,4]}}}},
          {"name":"alt","attachments":{"face":{"ink":{"width":4,"height":4}}}}
        ],
        "animations":{"slide":{"bones":{"root":{"translate":[{}, {"time":1,"x":8}]}}}}
    }"#;
    verify_admission(|atlas, limits, resolve| {
        SpineAsset::from_json(export, atlas, limits, resolve)
    });
}
