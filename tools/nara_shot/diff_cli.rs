use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use nara_shot::{VisualDiffError, VisualTolerance, assert_png_matches};

#[derive(Debug)]
pub struct Options {
    actual: PathBuf,
    golden: PathBuf,
    tolerance: VisualTolerance,
    out: Option<PathBuf>,
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let value = |arg: Option<OsString>, flag: &str| {
        arg.filter(|s| !s.is_empty() && !s.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(|| format!("missing value for {flag}"))
    };
    let actual = value(args.next(), "actual PNG")?.into();
    let golden = value(args.next(), "golden PNG")?.into();
    let mut tolerance = VisualTolerance::strict();
    let mut out = None;
    let mut seen = BTreeSet::new();
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or("expected a UTF-8 diff option")?;
        if !seen.insert(flag.to_owned()) {
            return Err(format!("repeated option {flag}"));
        }
        if flag == "--json" {
            continue;
        }
        let raw = value(args.next(), flag)?;
        if flag == "--out-diff" {
            out = Some(raw.into());
            continue;
        }
        let raw = raw.to_str().ok_or_else(|| format!("invalid {flag}"))?;
        let number = || {
            raw.parse::<f64>()
                .map_err(|_| format!("invalid number for {flag}"))
        };
        match flag {
            "--min-ssim" => tolerance.min_ssim = number()?,
            "--max-mae" => tolerance.max_mae = number()?,
            "--max-mismatch-ratio" => tolerance.max_mismatch_ratio = number()?,
            "--channel-tolerance" => {
                tolerance.channel_tolerance = raw
                    .parse()
                    .map_err(|_| format!("expected a byte for {flag}"))?
            }
            _ => return Err(format!("unknown diff option {flag}")),
        }
    }
    if !tolerance.is_valid() {
        return Err(VisualDiffError::InvalidTolerance.to_string());
    }
    Ok(Options {
        actual,
        golden,
        tolerance,
        out,
    })
}

pub fn run(options: Options, machine: bool) -> Result<ExitCode, VisualDiffError> {
    let report = assert_png_matches(
        &options.actual,
        &options.golden,
        options.tolerance,
        options.out.as_deref(),
    )?;
    let mut stdout = io::stdout().lock();
    if machine {
        let mut payload = serde_json::to_value(&report).map_err(io::Error::other)?;
        payload["schema_version"] = 1.into();
        payload["ok"] = report.passed.into();
        let diagnostics: Vec<_> = report
            .failure_reasons
            .iter()
            .map(|reason| {
                crate::diagnostic(
                    "nara.shot.diff_mismatch",
                    crate::wire::CaptureSeverity::Error,
                    reason,
                )
            })
            .collect();
        payload["diagnostics"] = serde_json::to_value(diagnostics).map_err(io::Error::other)?;
        if !report.passed {
            payload["failure_kind"] = "domain".into();
        }
        serde_json::to_writer(&mut stdout, &payload).map_err(io::Error::other)?;
        writeln!(stdout)?;
    } else {
        writeln!(
            stdout,
            "{} {}x{} | SSIM {:.6} MAE {:.6} RMSE {:.6} PSNR {:.2} dB | max delta {} | {} mismatches ({:.3}%)",
            if report.passed { "PASS" } else { "FAIL" },
            report.width,
            report.height,
            report.ssim,
            report.mae,
            report.rmse,
            report.psnr_db,
            report.max_channel_delta,
            report.mismatch_pixels,
            report.mismatch_ratio * 100.0
        )?;
        for reason in &report.failure_reasons {
            eprintln!("{reason}");
        }
    }
    Ok(ExitCode::from(u8::from(!report.passed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_options_are_independent_of_capture_budgets() {
        let parse_words = |words: &str| parse(words.split_whitespace().map(OsString::from));
        let options = parse_words("a.png b.png --min-ssim 0.985 --max-mae 0.02 --max-mismatch-ratio 0.01 --channel-tolerance 4 --out-diff diff.png --json").unwrap();
        assert_eq!(options.tolerance.min_ssim, 0.985);
        assert_eq!(options.tolerance.max_mae, 0.02);
        assert_eq!(options.tolerance.max_mismatch_ratio, 0.01);
        assert_eq!(options.tolerance.channel_tolerance, 4);
        assert_eq!(options.out.unwrap(), PathBuf::from("diff.png"));
        for words in [
            "a.png",
            "a b --channel-tolerance 256",
            "a b --json --json",
            "a b --out-diff --json",
            "a b --max-mae x",
            "a b --max-mae NaN",
            "a b --min-ssim -1.1",
            "a b --max-mismatch-ratio 1.1",
        ] {
            assert!(parse_words(words).is_err());
        }
    }
}
