"""Link a cross-crate integration test without adding a shipping dependency."""
import json
import os
from pathlib import Path
import subprocess


def main():
    packages = ("nara_app", "nara_asset", "nara_dev_runtime", "nara_input",
                "nara_render_core", "nara_render_host", "nara_ui", "nara_window")
    build = ["cargo", "+1.100.0", "build", "--locked", "--message-format=json-render-diagnostics",
             "--features", "nara_render_host/dev-runtime,nara_ui/wgpu,nara_ui/fret-source,nara_dev_runtime/ui-inspect"]
    for package in packages:
        build.extend(["-p", package])
    result = subprocess.run(build, stdout=subprocess.PIPE, check=True)
    libraries = {}
    directories = set()
    for line in result.stdout.splitlines():
        record = json.loads(line)
        if record["reason"] == "compiler-artifact":
            directories.update(Path(path).parent for path in record["filenames"])
            if record["target"]["name"] not in packages:
                continue
            for path in record["filenames"]:
                if path.endswith(".rlib"):
                    libraries[record["target"]["name"]] = Path(path)
    output = Path(os.environ["CARGO_TARGET_DIR"]) / ("lifecycle_ui.exe" if os.name == "nt" else "lifecycle_ui")
    test = ["rustc", "+1.100.0", "--edition=2024", "--test", str(Path(__file__).with_suffix(".rs")), "-o", str(output)]
    for package in packages:
        lib = libraries[package]
        test.extend(["--extern", f"{package}={lib}"])
    # Cargo can use either a shared deps directory or per-package output directories.
    paths = output.with_suffix(".rsp")
    for lib in libraries.values():
        # Direct artifacts are hard-linked into the profile root. Rustc also
        # needs the hashed transitive artifacts, including these direct crates.
        directories.update(p.parent for p in (lib.parent / "build" / lib.stem[3:]).glob("*/out/*.rlib") if p.samefile(lib))
        if (lib.parent / "deps").is_dir():
            directories.add(lib.parent / "deps")
    paths.write_text("".join(f"-Ldependency={p}\n" for p in sorted(directories)), encoding="utf8")
    subprocess.run([*test, "@" + str(paths)], check=True)
    subprocess.run([str(output)], check=True)


if __name__ == "__main__":
    main()
