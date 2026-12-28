use nara_video_render::VideoFit;
#[test]
fn cutscene_scaling() {
    let s = [640., 360.];
    let t = [320., 240.];
    for fit in [VideoFit::Fit, VideoFit::Letterbox] {
        assert_eq!(fit.rect(s, t), [0., 30., 320., 180.]);
    }
    assert_eq!(VideoFit::Stretch.rect(s, t), [0., 0., 320., 240.]);
    let [x, y, w, h] = VideoFit::Fill.rect(s, t);
    assert!(x < 0. && w > 320.);
    assert_eq!([y, h], [0., 240.]);
}
