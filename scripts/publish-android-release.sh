#!/usr/bin/env bash
set -euo pipefail
umask 077
phase="${1:?expected prepare, sign or publish}"
work="${RUNNER_TEMP:?}/voxgolem-mobile-release"

repo="${GITHUB_REPOSITORY:?}"
source="${GITHUB_SHA:?}"
version_pattern='(0|[1-9][0-9]{0,3})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})'
version="$(jq -er '.version | strings' apps/android-tauri/src-tauri/tauri.conf.json)"
[[ "$version" =~ ^$version_pattern$ ]]
version_code=$((BASH_REMATCH[1] * 1000000 + BASH_REMATCH[2] * 1000 + BASH_REMATCH[3]))
(( version_code > 0 && version_code <= 2100000000 ))
tag="mobile-v$version"
test "$(git rev-parse HEAD)" = "$source"
apk="vox-golem-android-$version-arm64-v8a.apk"
cert=android-release-certificate.pem
expected_cert=a2ece0a933a08f888d0cae846edaf6e54c95ab7f6e6be62f54dc652b0f84d1ed
tools="${ANDROID_HOME:?}/build-tools/36.0.0"

if [ "$phase" = prepare ]; then
  published="$(gh api --paginate "repos/$repo/releases?per_page=100" --jq '.[] | select(.draft == false and .prerelease == false) | .tag_name')"
  latest="$(sed -nE "s/^mobile-v($version_pattern)$/\1/p" <<< "$published" | sort -V | tail -n 1)"
  if [ -n "$latest" ] && [ "$(printf '%s\n' "$version" "$latest" | sort -V | tail -n 1)" = "$latest" ]; then
    printf 'Android %s does not advance the published version %s.\n' "$version" "$latest"
    exit 0
  fi
  if [ "$(gh api "repos/$repo/commits/main" --jq .sha)" != "$source" ]; then
    printf '%s\n' 'Skipping Android publication because main has advanced.'
    exit 0
  fi

  mkdir "$work" "$work/release" "$work/existing" "$work/draft"
  gh run download "${GITHUB_RUN_ID:?}" --repo "$repo" --name vox-golem-android-optimized-ci-arm64-debug-key --dir "$work/ci"
  (cd "$work/ci" && sha256sum --strict -c SHA256SUMS && test -s mapping.txt)

  if [ ! -x "$tools/apksigner" ]; then
    "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" 'build-tools;36.0.0'
  fi

  printf 'eligible=true\n' >> "${GITHUB_OUTPUT:?}"
  exit 0
fi

if [ "$phase" = sign ]; then
  trial="$work/ci/vox-golem-android-optimized-ci-arm64.apk"
  export JAVA_HOME="${JAVA_HOME_21_X64:?}" PATH="$JAVA_HOME_21_X64/bin:$PATH"
  key="$(mktemp "$work/key.XXXXXX")"
  trap 'rm -f -- "$key"' EXIT
  base64 --decode <<< "${ANDROID_RELEASE_KEYSTORE:?}" > "$key"
  unset ANDROID_RELEASE_KEYSTORE
  keytool -exportcert -rfc -keystore "$key" -alias voxgolem \
    -storepass:env ANDROID_RELEASE_PASSWORD -file "$work/release/$cert"
  fingerprint="$(openssl x509 -in "$work/release/$cert" -noout -fingerprint -sha256 | cut -d= -f2 | tr -d ':' | tr '[:upper:]' '[:lower:]')"
  test "$fingerprint" = "$expected_cert"
  bash scripts/sign-android-apk.sh "$trial" "$work/release/$apk" --ks "$key" \
    --ks-key-alias voxgolem --ks-pass env:ANDROID_RELEASE_PASSWORD > "$work/signature"
  unset ANDROID_RELEASE_PASSWORD
  rm "$key"
  grep -Fx "Signer #1 certificate SHA-256 digest: $expected_cert" "$work/signature"
  "$tools/aapt2" dump badging "$work/release/$apk" > "$work/badging"
  grep -F "package: name='dev.gitblame.voxgolem.android' versionCode='$version_code' versionName='$version'" "$work/badging"
  grep -Fx "native-code: 'arm64-v8a'" "$work/badging"
  if grep -q '^application-debuggable' "$work/badging"; then exit 1; fi
  (cd "$work/release" && sha256sum "$apk" "$cert" > SHA256SUMS)

  exit 0
fi

test "$phase" = publish
test "$(gh api "repos/$repo/commits/main" --jq .sha)" = "$source"
desktop_tag="$(gh api "repos/$repo/releases/latest" --jq .tag_name)"
[[ "$desktop_tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$ ]]
remote_tag="$(git ls-remote --tags origin "refs/tags/$tag")"
test -z "$remote_tag" || test "${remote_tag%%$'\t'*}" = "$source"
draft="$(gh api --paginate "repos/$repo/releases?per_page=100" --jq ".[] | select(.tag_name == \"$tag\")")"
if [ -z "$draft" ]; then
  gh release create "$tag" --repo "$repo" --target "$source" --draft --latest=false \
    --title "VoxGolem Mobile $version" --notes "Signed ARM64 Android release from $source."
else
  jq -e --arg source "$source" '.draft and (.prerelease | not) and .target_commitish == $source' <<< "$draft" >/dev/null
fi
assets="$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')"
for asset in "$apk" "$cert" SHA256SUMS; do
  if grep -Fxq "$asset" <<< "$assets"; then
    gh release download "$tag" --repo "$repo" --pattern "$asset" --dir "$work/existing"
    cmp "$work/release/$asset" "$work/existing/$asset"
  else
    test "$(gh release view "$tag" --repo "$repo" --json isDraft --jq .isDraft)" = true
    gh release upload "$tag" --repo "$repo" "$work/release/$asset"
  fi
done
gh release download "$tag" --repo "$repo" --dir "$work/draft"
(cd "$work/draft" && sha256sum --strict -c SHA256SUMS)
test "$(find "$work/draft" -maxdepth 1 -type f | wc -l)" -eq 3
for asset in "$apk" "$cert" SHA256SUMS; do cmp "$work/release/$asset" "$work/draft/$asset"; done
test "$(gh api "repos/$repo/commits/main" --jq .sha)" = "$source"
test "$(gh release view "$tag" --repo "$repo" --json isDraft --jq .isDraft)" = true
gh release edit "$tag" --repo "$repo" --draft=false --latest=false
test "$(gh api "repos/$repo/commits/$tag" --jq .sha)" = "$source"
current_desktop_tag="$(gh api "repos/$repo/releases/latest" --jq .tag_name)"
[[ "$current_desktop_tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$ ]]
curl -fsSL --retry 2 "https://github.com/$repo/releases/download/$tag/$apk" | cmp - "$work/release/$apk"
