#!/usr/bin/env bash
# Use the same optimizer version for measured budgets and published demos.
set -euo pipefail

archive=binaryen-version_130-x86_64-linux.tar.gz
sha256=0a18362361ad05465118cd8eeb72edaeec89de6894bc283576ef4e07aa3babcc
directory="${RUNNER_TEMP:?}/nara-binaryen"
mkdir -p "$directory"
curl --fail --silent --show-error --location --retry 3 --connect-timeout 30 \
  "https://github.com/WebAssembly/binaryen/releases/download/version_130/$archive" -o "$directory/$archive"
printf '%s  %s\n' "$sha256" "$directory/$archive" | sha256sum --check
tar -xzf "$directory/$archive" -C "$directory" binaryen-version_130/bin/wasm-opt
optimizer="$directory/binaryen-version_130/bin/wasm-opt"
"$optimizer" --version
printf 'NARA_WASM_OPT=%s\n' "$optimizer" >> "${GITHUB_ENV:?}"
