//! WebCodecs is provided by the browser. Native hosts install their own decoder.
#![forbid(unsafe_code)]
/// The persistent destination shared by browser and native presentation code.
pub use nara_video_render::VideoTexture;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod browser;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use browser::*;

#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
fn valid_timestamp(pts: i64) -> bool {
    // WebIDL long long reserves the lowest safe integer for non-display pictures.
    const MAX_SAFE: i64 = (1_i64 << 53) - 1;
    pts > -MAX_SAFE && pts <= MAX_SAFE
}

#[cfg(test)]
mod tests {
    #[test]
    fn timestamps_exclude_the_invisible_sentinel_and_unsafe_integers() {
        let limit = (1_i64 << 53) - 1;
        for t in [i64::MIN, -limit - 1, -limit, limit + 1, i64::MAX] {
            assert!(!super::valid_timestamp(t));
        }
        for t in [-limit + 1, 0, limit] {
            assert!(super::valid_timestamp(t));
        }
    }
    #[test]
    fn inline_bridge_reserves_timestamp_updates_live_credit_and_commits_after_decode() {
        let js = include_str!("browser.rs");
        assert!(js.contains("invisibleTimestamp=Number.MIN_SAFE_INTEGER"));
        assert!(js.contains("timestamp:invisible?invisibleTimestamp:pts"));
        assert!(js.contains("f.timestamp===invisibleTimestamp"));
        let credit = js
            .split_once("function credit(s,n){")
            .unwrap()
            .1
            .split_once('}')
            .unwrap()
            .0;
        assert!(credit.contains("s.credit=n") && credit.contains("if(!s.started)s.outputLimit=n"));
        let decode = js.find("s.decoder.decode(chunk)").unwrap();
        for mark in ["s.awaitKey=false", "s.started=true"] {
            assert!(js.find(mark).unwrap() > decode);
        }
    }
}
