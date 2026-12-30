"""Run the host rollback contract without adding replay to the shipping bridge."""
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    result = subprocess.run(
        ["cargo", "+1.100.0", "build", "--locked", "--message-format=json",
         "-p", "nara_gridmap_3d_bridge", "-p", "nara_nav", "-p", "nara_input",
         "--no-default-features", "--features",
         "nara_gridmap_3d_bridge/nav,nara_nav/rollback,nara_input/replay"],
        check=True, stdout=subprocess.PIPE, text=True,
    )
    libraries = {}
    search = set()
    for item in map(json.loads, result.stdout.splitlines()):
        if item["reason"] == "compiler-artifact":
            for path in item["filenames"]:
                search.add(Path(path).parent)
                if path.endswith(".rlib"):
                    libraries[item["target"]["name"]] = Path(path)
    profile = libraries["nara_gridmap_3d_bridge"].parent
    with tempfile.TemporaryDirectory(dir=profile) as directory:
        args = ["rustc", "+1.100.0", "--edition=2024", "--test", "--out-dir", directory,
                Path(__file__).with_name("nav_digest.rs")]
        for path in sorted(search):
            args.extend(["-L", f"dependency={path}"])
        for name in ("nara_app", "nara_gridmap_3d", "nara_gridmap_3d_bridge", "nara_input", "nara_nav"):
            args.extend(["--extern", f"{name}={libraries[name]}"])
        subprocess.run(args, check=True)
        binary = "nav_digest.exe" if os.name == "nt" else "nav_digest"
        subprocess.run([Path(directory) / binary], check=True)


if __name__ == "__main__":
    main()
