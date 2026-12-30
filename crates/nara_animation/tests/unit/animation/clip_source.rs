use super::*;
use nara_core::{Quat, Vec2, Vec3, Vec4};

#[test]
fn pretty_source_is_stable_and_lossless() {
    use KeyframeValue as V;
    let values = [
        (V::F32(-0.125), Easing::Linear),
        (V::Vec2(Vec2::X), Easing::QuadInOut),
        (V::Vec3(Vec3::Y), Easing::SineOut),
        (V::Vec4(Vec4::Z), Easing::BackIn),
        (V::Quat(Quat::IDENTITY), Easing::CubicInOut),
        (V::Color(Color::rgba(0.1, 0.2, 0.3, 0.4)), Easing::ExpoIn),
        (V::Bool(true), Easing::Step),
        (V::I64(i64::MIN), Easing::BounceOut),
        (V::String("say \"hello\"\n雪".into()), Easing::ElasticInOut),
    ];
    let child = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let tracks: Vec<_> = values
        .into_iter()
        .enumerate()
        .map(|(index, (value, easing))| {
            let mut key = PropertyKeyframe::new(Duration::from_nanos(7), value, easing);
            if index == 0 {
                key = key.with_tangents(V::F32(-2.0), V::F32(1.25));
            }
            PropertyTrack::new(
                (index == 0).then_some(child),
                ComponentTypeId::new("game.Light"),
                format!("lights[{index}].value").parse().unwrap(),
                vec![key],
            )
            .unwrap()
        })
        .collect();
    for mode in [
        PropertyPlaybackMode::Once,
        PropertyPlaybackMode::Loop,
        PropertyPlaybackMode::PingPong,
    ] {
        let clip = PropertyAnimationClip::new(
            Duration::from_nanos(u64::MAX),
            mode,
            tracks.clone(),
            vec![PropertyMarker {
                time: Duration::from_nanos(29),
                name: "start".into(),
            }],
        )
        .unwrap();
        let text = clip.to_ron().unwrap();
        let parsed = PropertyAnimationClip::from_ron(&text).unwrap();
        assert_eq!(parsed, clip);
        assert_eq!(parsed.to_ron().unwrap(), text);
    }
}
