#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  printf 'Usage: %s INPUT_APK OUTPUT_APK APKSIGNER_SIGNER_OPTIONS...\n' "$0" >&2
  exit 2
fi

input="$1"
output="$2"
shift 2
: "${ANDROID_HOME:?ANDROID_HOME is required}"
tools="$ANDROID_HOME/build-tools/36.0.0"
test -s "$input"
if [ -e "$output" ] || [ -L "$output" ]; then
  printf 'Output APK already exists: %s\n' "$output" >&2
  exit 1
fi

work_dir="$(mktemp -d "$(dirname -- "$output")/.apk-signing.XXXXXX")"
trap 'rm -rf -- "$work_dir"' EXIT

"$tools/zipalign" -P 16 -f 4 "$input" "$work_dir/aligned.apk"
"$tools/apksigner" sign "$@" --v4-signing-enabled false \
  --out "$work_dir/signed.apk" "$work_dir/aligned.apk"
"$tools/zipalign" -c -P 16 4 "$work_dir/signed.apk"
"$tools/apksigner" verify --verbose --print-certs "$work_dir/signed.apk"
ln -T -- "$work_dir/signed.apk" "$output"
