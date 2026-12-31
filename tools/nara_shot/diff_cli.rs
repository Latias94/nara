use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use nara_dev_capture::diff::{
    VisualDiffError, VisualDiffFailure, VisualTolerance, assert_png_matches,
};

#[derive(Debug)]
pub struct Options {
    actual: PathBuf,
    golden: PathBuf,
    tolerance: VisualTolerance,
    out: Option<PathBuf>,
}

pub fn options(args: nara_capture_args::DiffArgs) -> Result<Options, String> {
    Ok(Options {
        tolerance: args.tolerance()?,
        actual: args.actual,
        golden: args.golden,
        out: args.out,
    })
}

pub fn exit_code(kind: VisualDiffFailure) -> u8 {
    match kind {
        VisualDiffFailure::Domain => 1,
        VisualDiffFailure::Usage => 2,
        VisualDiffFailure::Tool => 3,
    }
}

pub fn run(
    options: Options,
    output: crate::args::OutputFormat,
) -> Result<ExitCode, VisualDiffError> {
    // The heatmap path is the only filesystem path serialized in VisualDiffReport.
    if output.machine()
        && options
            .out
            .as_ref()
            .is_some_and(|path| path.to_str().is_none())
    {
        return Err(VisualDiffError::InvalidOutput(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--out requires a UTF-8 path for machine output",
        )));
    }
    let report = assert_png_matches(
        &options.actual,
        &options.golden,
        options.tolerance,
        options.out.as_deref(),
    )?;
    let code = if report.passed {
        0
    } else {
        exit_code(VisualDiffFailure::Domain)
    };
    if output.machine() {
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
        return Ok(crate::write_json(Ok(payload), code, output));
    }
    let mut stdout = io::stdout().lock();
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
    Ok(ExitCode::from(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_options_are_independent_of_capture_budgets() {
        let parse_words = |words: &str| {
            crate::args::parse(
                std::iter::once("diff")
                    .chain(words.split_whitespace())
                    .map(Into::into)
                    .collect(),
            )
            .map(|command| match command {
                crate::args::Command::Diff(options) => options,
                _ => panic!(),
            })
        };
        let options = parse_words("a.png b.png --min-ssim 0.985 --max-mae 0.02 --max-mismatch-ratio 0.01 --channel-tolerance 4 --out diff.png --json").unwrap();
        assert_eq!(options.tolerance.min_ssim, 0.985);
        assert_eq!(options.tolerance.max_mae, 0.02);
        assert_eq!(options.tolerance.max_mismatch_ratio, 0.01);
        assert_eq!(options.tolerance.channel_tolerance, 4);
        assert_eq!(options.out.unwrap(), PathBuf::from("diff.png"));
        for words in [
            "a.png",
            "a b --channel-tolerance 256",
            "a b --json --json",
            "a b --out --json",
            "a b --max-mae x",
            "a b --max-mae NaN",
            "a b --min-ssim -1.1",
            "a b --max-mismatch-ratio 1.1",
        ] {
            assert!(parse_words(words).is_err());
        }
    }
}
