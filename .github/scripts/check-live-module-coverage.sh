#!/usr/bin/env bash
# Exercise native fixtures and the real artifact before checking live-runtime files.
set -euo pipefail
minimum="${1:-90}"
report="${2:-live-module-coverage.json}"
manifest="crates/tinyvoice-module/Cargo.toml"
# One coverage environment for every build and run below, so the report sees
# the unit tests and the real artifact under the same target directory.
eval "$(cargo llvm-cov show-env --manifest-path "$manifest" --export-prefix)"
cargo test --locked --manifest-path "$manifest" --all-features --lib
# all-features selects static-link; the loader needs the default dynamic build.
# Where cargo puts that cdylib depends on its build-dir layout, so take the
# paths cargo reports for this build instead of assuming one.
build_json="$(cargo build --locked --manifest-path "$manifest" --example verify_module --message-format=json)"
module_lib="$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "tinyvoice_module" and (.target.kind | index("cdylib"))) | .filenames[] | select(endswith(".so"))' <<<"$build_json")"
verify_module="$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "verify_module") | .executable // empty' <<<"$build_json")"
if [[ -z "$module_lib" || "$module_lib" == *$'\n'* || ! -f "$module_lib" || ! -x "$verify_module" ]]; then
  echo "could not locate the module cdylib and verify_module example in the cargo build output" >&2
  exit 1
fi
"$verify_module" "$module_lib"
cargo llvm-cov report --manifest-path "$manifest" --json --output-path "$report"
require_runtime_coverage() {
  local prefix="$1"
  local expected="$2"
count="$(jq --arg prefix "$prefix" '[.data[].files[] | select(.filename | startswith($prefix)) | select(.filename | endswith("_tests.rs") | not) | select(.summary.lines.count > 0)] | length' "$report")"
if [[ "$count" -ne "$expected" ]]; then
  echo "expected $expected covered runtime source files under $prefix, found $count" >&2
  exit 1
fi
jq -r --arg prefix "$prefix" '.data[].files[] | select(.filename | startswith($prefix)) | select(.filename | endswith("_tests.rs") | not) | select(.summary.lines.count > 0) | "\(.filename): \(.summary.lines.percent)%"' "$report"
failures="$(jq -r --arg prefix "$prefix" --argjson minimum "$minimum" '.data[].files[] | select(.filename | startswith($prefix)) | select(.filename | endswith("_tests.rs") | not) | select(.summary.lines.count > 0) | select(.summary.lines.percent < $minimum) | "\(.filename): \(.summary.lines.percent)%"' "$report")"
if [[ -n "$failures" ]]; then
  printf 'Runtime files below %s%% line coverage:\n%s\n' "$minimum" "$failures" >&2
  exit 1
fi

}
require_runtime_coverage "$(pwd -P)/crates/tinyvoice-module/src/service/live/" 6
require_runtime_coverage "$(pwd -P)/crates/tinyvoice-module/src/service/relay_runtime/" 2
