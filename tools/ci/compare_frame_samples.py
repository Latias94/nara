r"""Compare perf_soak reports, ordered oldest first (directories by filename).

    python -B tools/ci/compare_frame_samples.py --baseline baselines/ \
        --candidate previous.json current.json

For one batch per invocation, pass --archive-dir DIR to retain candidate
reports and use them as preceding batches. Keep that directory separate from
the accepted baselines. A new machine or scenario starts in archive-only mode.
Exit 0 for a pass or insufficient history, 1 for regression, 2 for input errors.
"""

import argparse
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation
import json
from pathlib import Path
from statistics import median
import tempfile
import time
from typing import Optional


@dataclass
class Report:
    host: str
    p95: dict[str, Decimal]
    run_id: Optional[str]
    data: bytes


def read_report(path: Path) -> Report:
    data = path.read_bytes()
    doc = json.loads(data, parse_float=Decimal)
    if not isinstance(doc, dict):
        raise ValueError(f"{path}: expected a report object")
    host = doc.get("host_fingerprint")
    if not isinstance(host, str) or not host.strip():
        raise ValueError(f"{path}: missing host_fingerprint")
    run_id = doc.get("run_id")
    if run_id is not None and (not isinstance(run_id, str) or not run_id.strip()):
        raise ValueError(f"{path}: invalid run_id")
    rows = doc.get("scenarios")
    if not isinstance(rows, list) or not rows:
        raise ValueError(f"{path}: expected a nonempty scenarios array")
    samples = {}
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError(f"{path}: expected a scenario object")
        name = row.get("name")
        if not isinstance(name, str) or not name.strip() or name in samples:
            raise ValueError(f"{path}: missing or duplicate scenario name {name!r}")
        value = row.get("p95_ms")
        if type(value) not in (int, Decimal) or not Decimal(value).is_finite() or value < 0:
            raise ValueError(f"{path}: invalid p95_ms for {name}")
        samples[name] = Decimal(value)
    return Report(host, samples, run_id, data)


def reports(paths):
    for path in paths:
        if path.is_dir():
            for child in sorted(path.glob("*.json")):
                yield read_report(child)
        else:
            yield read_report(path)


def compare(baselines, candidates, threshold_pct, consecutive):
    current = candidates[-1]
    history = [r for r in baselines if r.host == current.host]
    batches = [r for r in candidates if r.host == current.host][-consecutive:]
    failed = False
    for name, value in current.p95.items():
        values = [r.p95[name] for r in history if name in r.p95][-5:]
        reference = median(values) if values else 0
        if reference == 0:
            print(f"ARCHIVE {name}: no positive same-host baseline")
            continue
        limit = reference * (100 + threshold_pct) / 100
        streak = 0
        for batch in reversed(batches):
            if name not in batch.p95 or batch.p95[name] <= limit:
                break
            streak += 1
        regression = streak == consecutive
        failed |= regression
        status = "REGRESSION" if regression else "OK"
        print(f"{status} {name}: p95={value} ms, median={reference} ms "
              f"(n={len(values)}), above +{threshold_pct}% {streak}/{consecutive}")
    return int(failed)


def archive_report(directory, report):
    output = tempfile.NamedTemporaryFile(
        dir=directory, prefix=f"{time.time_ns():020}-", delete=False
    )
    path = Path(output.name)
    try:
        with output:
            output.write(report.data)
        path.replace(path.with_suffix(".json"))
    finally:
        path.unlink(missing_ok=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--baseline", "--history", type=Path, nargs="+", required=True,
                        help="accepted reports or directories, oldest first")
    parser.add_argument("--candidate", type=Path, nargs="+", required=True,
                        help="candidate batches, oldest first, ending with the batch to check")
    parser.add_argument("--archive-dir", type=Path, help="persist candidate batches across calls")
    parser.add_argument("--threshold-pct", default="10")
    parser.add_argument("--consecutive", type=int, default=2)
    args = parser.parse_args(argv)
    try:
        threshold = Decimal(args.threshold_pct)
    except InvalidOperation:
        parser.error("--threshold-pct must be numeric")
    if not threshold.is_finite() or threshold < 0 or args.consecutive < 1:
        parser.error("expected a finite nonnegative threshold and positive batch count")
    try:
        baselines = list(reports(args.baseline))
        incoming = list(reports(args.candidate))
        if not incoming:
            parser.error("no candidate reports")
        archive = args.archive_dir
        previous = []
        if archive:
            archive.mkdir(parents=True, exist_ok=True)
            previous = list(reports([archive]))
        batches = {}
        for index, report in enumerate(previous + incoming):
            # Rechecking a batch cannot count as another consecutive run.
            key = (report.host, report.run_id or index)
            batches.pop(key, None)
            batches[key] = report
        result = compare(baselines, list(batches.values()), threshold, args.consecutive)
        if archive:
            for report in incoming:
                archive_report(archive, report)
        return result
    except (OSError, ValueError, ArithmeticError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
