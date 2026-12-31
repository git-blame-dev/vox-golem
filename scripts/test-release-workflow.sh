#!/usr/bin/env bash
set -eu -o pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p /tmp/opencode
temp_dir="$(mktemp -d /tmp/opencode/release-workflow.XXXXXX)"
trap 'rm -rf "$temp_dir"' EXIT

target='0123456789abcdef0123456789abcdef01234567'
candidate='v2026.7.27-42'
test "$(CI_DESKTOP_VERSION="${candidate#v}" make --no-print-directory -s -C "$root" app-version)" = "${candidate#v}"
if CI_DESKTOP_VERSION=invalid make --no-print-directory -s -C "$root" app-version; then
  echo "Accepted invalid desktop release version." >&2
  exit 1
fi

# Execute the actual CI packaging recipes with a synthetic build boundary.
# A second build or staging before the versioned build must fail even when the
# workflow's archive label claims the expected version.
mkdir -p "$temp_dir/native/bin" "$temp_dir/native/project"
cat > "$temp_dir/native/bin/make" <<'EOF'
#!/usr/bin/env bash
set -eu
case "$*" in
  dist|update-bundle)
    test ! -e build-count || { printf '%s\n' 'Redundant native app build.' >&2; exit 1; }
    printf '%s\n' 1 > build-count
    mkdir -p target/release/bundle/appimage
    version=unversioned
    [ "$*" != update-bundle ] || version="$EXPECTED_VERSION"
    printf '%s\n' "$version" > target/release/vox-golem
    chmod +x target/release/vox-golem
    cp target/release/vox-golem target/release/bundle/appimage/VoxGolem.AppImage
    if [ "$*" = dist ]; then
      mkdir -p dist/VoxGolem
      cp target/release/vox-golem dist/VoxGolem/vox-golem
    fi
    ;;
  stage-linux-existing)
    test "$(cat target/release/vox-golem)" = "$EXPECTED_VERSION"
    mkdir -p dist/VoxGolem
    cp target/release/vox-golem dist/VoxGolem/vox-golem
    ;;
  packaged-smoke)
    test "$(cat dist/VoxGolem/vox-golem)" = "$EXPECTED_VERSION"
    cmp target/release/vox-golem dist/VoxGolem/vox-golem
    ;;
  update-bundle-smoke)
    cmp target/release/vox-golem target/release/bundle/appimage/VoxGolem.AppImage
    ;;
  *) printf 'Unexpected CI make invocation: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
cat > "$temp_dir/native/bin/xvfb-run" <<'EOF'
#!/usr/bin/env bash
set -eu
test "$1" = -a
shift
exec "$@"
EOF
chmod 0755 "$temp_dir/native/bin/"*
native_command="$(bun -e '
  import assert from "node:assert/strict";
  const [root] = Bun.argv.slice(1);
  const workflow = Bun.YAML.parse(await Bun.file(`${root}/.github/workflows/ci.yml`).text());
  const steps = workflow.jobs["native-artifact"].steps;
  const start = steps.findIndex((step) => step.name === "Determine application version");
  const end = steps.findIndex((step) => step.name === "Archive Linux artifacts with executable modes");
  assert.ok(start >= 0 && end > start);
  for (const step of steps.slice(start + 1, end + 1)) {
    assert.ok(step.run, "native packaging step must be executable");
    console.log("(");
    for (const [key, value] of Object.entries(step.env ?? {})) {
      const resolved = value === "${{ steps.app_version.outputs.version }}" ? "2026.7.27-42" :
        value === "${{ github.token }}" ? "synthetic-token" : value;
      assert.match(key, /^[A-Z_]+$/);
      console.log(`export ${key}=${JSON.stringify(resolved)}`);
    }
    console.log(step.run);
    console.log(")");
  }
' "$root")"
(
  cd "$temp_dir/native/project"
  PATH="$temp_dir/native/bin:$PATH" GITHUB_SHA="$target" EXPECTED_VERSION='2026.7.27-42' \
    bash -e -o pipefail -c "$native_command"
  test "$(tar -xOzf vox-golem-linux.tar.gz VoxGolem/vox-golem)" = '2026.7.27-42'
  test "$(tar -xOzf vox-golem-linux.tar.gz APP_VERSION)" = '2026.7.27-42'
  test "$(tar -xOzf vox-golem-linux.tar.gz SOURCE_SHA)" = "$target"
  test "$(cat build-count)" = 1
)
printf '%s\n' 'Native artifact workflow regression passed.'
if [ "${1:-}" = --native-artifact-only ]; then exit 0; fi

project="$temp_dir/project"
mkdir -p "$project/scripts" "$project/apps/desktop-tauri/src-tauri" \
  "$project/linux" "$project/windows" "$temp_dir/bin"
cp "$root"/scripts/{assert-release-version-newer.sh,finalize-release-assets.sh,generate-update-manifest.sh,preflight-release.sh,select-updater-manifest-url.sh,verify-release-assets.sh} "$project/scripts/"
cp "$root/apps/desktop-tauri/src-tauri/tauri.conf.json" "$project/apps/desktop-tauri/src-tauri/"

workflow_step() {
  bun -e '
    const [path, name, job = "release"] = Bun.argv.slice(1);
    const workflow = Bun.YAML.parse(await Bun.file(path).text());
    const step = workflow.jobs[job].steps.find((candidate) => candidate.name === name);
    if (!step?.run) throw new Error(`workflow step not found: ${name}`);
    process.stdout.write(`${step.run}\n`);
  ' "$root/.github/workflows/release.yml" "$@"
}

bun -e '
  import assert from "node:assert/strict";
  const workflow = Bun.YAML.parse(await Bun.file(Bun.argv[1]).text());
  assert.deepEqual(Object.keys(workflow.on), ["workflow_call"]);
  assert.deepEqual(workflow.on.workflow_call.inputs.version, {type: "string", required: true});
  assert.equal(workflow.jobs.release.needs, "preflight");
  assert.match(workflow.jobs.release.if, /needs.preflight.outputs.build == \u0027true\u0027/);
  const ci = Bun.YAML.parse(await Bun.file(new URL("./ci.yml", `file://${Bun.argv[1]}`)).text());
  assert.equal(ci.permissions.contents, "read");
  assert.equal(ci.jobs.plan.permissions.contents, "write");
  assert.match(ci.jobs.plan.if, /github.ref == .refs\/heads\/main. && github.event_name != .pull_request./);
  assert.equal(ci.jobs["validation-plan"].permissions, undefined);
  assert.deepEqual(ci.jobs["validation-plan"].steps, ci.jobs.plan.steps);
  assert.equal(workflow.jobs.preflight.permissions.contents, "write");
  const desktopVersion = "${{ needs.plan.outputs.desktop_version }}";
  const phoneVersion = "${{ needs.plan.outputs.phone_version }}";
  assert.deepEqual(ci.jobs["desktop-release"].needs, ["plan", "test", "native-artifact", "windows-artifact"]);
  assert.equal(ci.jobs["desktop-release"].with.version, desktopVersion);
  assert.equal(workflow.concurrency.queue, "max");
  assert.equal(ci.jobs["mobile-release"].concurrency.queue, "max");
  assert.equal(ci.jobs["mobile-release"].env.ANDROID_APP_VERSION, phoneVersion);
  const phoneBuild = ci.jobs["android-artifact"].steps.find(step => step.run === "make android-release");
  assert.equal(phoneBuild.env.ANDROID_APP_VERSION, phoneVersion);
  assert.equal(workflow.jobs.preflight.outputs.build, "${{ steps.eligibility.outputs.build }}");
  const identity = workflow.jobs.preflight.steps.find(step => step.name === "Compute candidate identity");
  assert.equal(identity.env.APP_VERSION, "${{ inputs.version }}");
  assert.match(identity.run, /scripts\/select-release-version\.sh/);
  const steps = workflow.jobs.release.steps;
  const index = name => steps.findIndex(step => step.name === name);
  const verify = index("Verify desktop candidates");
  const finalizer = index("Sign and validate final canonical bytes");
  const publisher = index("Complete and publish draft");
  assert.ok(verify >= 0 && verify < finalizer && finalizer < publisher);
  for (const [job, platform] of [["native-artifact", "linux"], ["windows-artifact", "windows"]]) {
    assert.equal(ci.jobs[job].env.CI_DESKTOP_VERSION, desktopVersion);
    const upload = ci.jobs[job].steps.find(step => step.uses?.startsWith("actions/upload-artifact@"));
    const download = steps.slice(0, verify).find(step => step.with?.path === platform);
    assert.match(download.uses, /^actions\/download-artifact@[0-9a-f]{40}$/);
    assert.deepEqual(download.with, {name: upload.with.name, path: platform});
  }
  assert.ok(steps.slice(0, finalizer).some(step => step.uses === "./.github/actions/ci-tauri"));
  for (const step of steps) {
    assert.doesNotMatch(step.uses ?? "", /tauri-apps\/tauri-action/);
    assert.doesNotMatch(step.run ?? "", /\bmake |cargo build/);
    if (step.env?.TAURI_SIGNING_PRIVATE_KEY) assert.equal(step, steps[finalizer]);
  }
' "$root/.github/workflows/release.yml"

cat > "$temp_dir/bin/cargo-tauri" <<'EOF'
#!/usr/bin/env bash
set -eu
for argument in "$@"; do payload="$argument"; done
printf '%s' 'synthetic signature' | base64 > "$payload.sig"
EOF
cat > "$temp_dir/bin/minisign" <<'EOF'
#!/usr/bin/env bash
set -eu
exit 0
EOF
chmod 0755 "$temp_dir/bin/"* "$project/scripts/"*.sh
cp "$temp_dir/native/project/vox-golem-linux.tar.gz" "$project/linux/"
installer="vox-golem-windows-x86_64-${candidate}-setup.exe"
printf '%s' 'Windows installer bytes' > "$project/windows/$installer"
verify_command="$(workflow_step 'Verify desktop candidates')"
(
  cd "$project"
  export GITHUB_SHA="$target" APP_VERSION="${candidate#v}" TAG="$candidate"
  for field in SOURCE_SHA APP_VERSION; do
    printf '%s\n' "$target" > windows/SOURCE_SHA
    printf '%s\n' "$APP_VERSION" > windows/APP_VERSION
    printf '%s\n' wrong > "windows/$field"
    if bash -e -o pipefail -c "$verify_command"; then
      echo "Accepted mismatched $field." >&2
      exit 1
    fi
  done
  printf '%s\n' "$APP_VERSION" > windows/APP_VERSION
  bash -e -o pipefail -c "$verify_command"
)
finalizer_command="$(workflow_step 'Sign and validate final canonical bytes')"
(
  cd "$project"
  PATH="$temp_dir/bin:$PATH" MINISIGN="$temp_dir/bin/minisign" \
    TAURI_SIGNER="$temp_dir/bin/cargo-tauri" \
    GITHUB_REPOSITORY='example/repository' GITHUB_SHA='0123456789abcdef0123456789abcdef01234567' \
    APP_VERSION='2026.7.27-42' TAG='v2026.7.27-42' \
    TAURI_SIGNING_PRIVATE_KEY='synthetic key' TAURI_SIGNING_PRIVATE_KEY_PASSWORD='' \
    bash -e -o pipefail -c "$finalizer_command"
)
cmp "$project/windows/$installer" "$project/dist-final/$installer"
cmp "$project/linux/VoxGolem.AppImage" "$project/dist-final/vox-golem-linux-x86_64-${candidate}.AppImage"
test "$(<"$project/release-notes.md")" = 'Automated release from 0123456789abcdef0123456789abcdef01234567.'

cat > "$temp_dir/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -eu -o pipefail
command="$1"; shift
if [ "$command" = api ]; then
  include=false; jq_filter=; endpoint=
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --include) include=true; shift ;;
      --paginate) shift ;;
      --jq) jq_filter="$2"; shift 2 ;;
      *) endpoint="$1"; shift ;;
    esac
  done
  case "$endpoint" in
    *'/releases?per_page=100')
      [ "${FAKE_RELEASE_API_ERROR:-}" != true ] || exit 1
      if [ -n "$jq_filter" ]; then jq -c "$jq_filter" <<<"${FAKE_RELEASES:-[]}"; else printf '%s\n' "${FAKE_RELEASES:-[]}"; fi
      ;;
    *'/git/ref/tags/'*)
      case "${FAKE_TAG_STATE:-absent}" in
        present) printf '%s\n%s\n' 'HTTP/2 200 OK' '{"object":{"sha":"tag-object"}}' ;;
        absent) printf '%s\n' 'HTTP/2 404 Not Found'; exit 1 ;;
        error) printf '%s\n' 'HTTP/2 500 Internal Server Error'; exit 1 ;;
      esac
      ;;
    *'/commits/'*)
      [ "${FAKE_TAG_PEEL_ERROR:-}" != true ] || exit 1
      printf '%s\n' "${FAKE_TAG_SHA:?FAKE_TAG_SHA is required}"
      ;;
    *) exit 2 ;;
  esac
  exit 0
fi
test "$command" = release
test "$1" = download; shift 2
destination=
while [ "$#" -gt 0 ]; do
  if [ "$1" = --dir ]; then destination="$2"; shift 2; else shift; fi
done
cp "$FAKE_RELEASE_ASSETS/"* "$destination/"
EOF
cat > "$temp_dir/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -eu
output=
while [ "$#" -gt 0 ]; do
  if [ "$1" = --output ]; then output="$2"; shift 2; else shift; fi
done
cp "$FAKE_MANIFEST" "$output"
EOF
chmod 0755 "$temp_dir/bin/gh" "$temp_dir/bin/curl"

preflight_command="$(workflow_step 'Verify release eligibility' preflight)"
draft="$(jq -cn --arg tag "$candidate" --arg target "$target" '[{tag_name:$tag,target_commitish:$target,draft:true,prerelease:false,assets:[]}]')"
published="$(jq -cn --arg tag "$candidate" --arg target "$target" '[{tag_name:$tag,target_commitish:$target,draft:false,prerelease:false,assets:[]}]')"

invoke_preflight() {
  local releases="$1" tag_state="$2" tag_sha="${3:-$target}" manifest="${4:-}"
  preflight_output_file="$temp_dir/github-output"
  preflight_stdout_file="$temp_dir/preflight-stdout"
  : > "$preflight_output_file"
  : > "$preflight_stdout_file"
  set +e
  (
    cd "$project"
    PATH="$temp_dir/bin:$PATH" MINISIGN="$temp_dir/bin/minisign" GH_TOKEN='synthetic token' \
      GITHUB_OUTPUT="$preflight_output_file" GITHUB_REPOSITORY='example/repository' \
      TAG="$candidate" APP_VERSION='2026.7.27-42' TARGET_SHA="$target" \
      FAKE_RELEASES="$releases" FAKE_TAG_STATE="$tag_state" FAKE_TAG_SHA="$tag_sha" \
      FAKE_RELEASE_ASSETS="$project/dist-final" FAKE_MANIFEST="$manifest" \
      FAKE_RELEASE_API_ERROR="${FAKE_RELEASE_API_ERROR:-}" \
      FAKE_TAG_PEEL_ERROR="${FAKE_TAG_PEEL_ERROR:-}" \
      bash -e -o pipefail -c "$preflight_command" > "$preflight_stdout_file"
  )
  preflight_status=$?
  set -e
}

expect_preflight_success() {
  local expected="$1"; shift
  invoke_preflight "$@"
  if [ "$preflight_status" -ne 0 ]; then
    printf 'Preflight unexpectedly failed with status %s.\n' "$preflight_status" >&2
    exit 1
  fi
  test ! -s "$preflight_stdout_file"
  test "$(<"$preflight_output_file")" = "$expected"
}

expect_preflight_failure() {
  invoke_preflight "$@"
  if [ "$preflight_status" -eq 0 ]; then
    printf 'Preflight unexpectedly succeeded with output %s.\n' "$(<"$preflight_output_file")" >&2
    exit 1
  fi
}

expect_preflight_success 'build=true' '[]' absent
expect_preflight_success 'build=true' "$draft" absent
expect_preflight_success 'build=true' "$draft" present "$target"
expect_preflight_success 'build=false' "$published" present "$target"

for failure in \
  '[] present deadbeef' \
  "$draft present deadbeef" \
  "$published absent $target" \
  "$published present deadbeef" \
  '[] error deadbeef'; do
  read -r releases tag_state tag_sha <<< "$failure"
  expect_preflight_failure "$releases" "$tag_state" "$tag_sha"
done

FAKE_RELEASE_API_ERROR=true expect_preflight_failure '[]' absent
FAKE_TAG_PEEL_ERROR=true expect_preflight_failure "$draft" present "$target"

printf '%s\n' '{"version":"2026.7.26-1"}' > "$temp_dir/prior-latest.json"
history='[{"tag_name":"v2026.7.26-1","target_commitish":"older","draft":false,"prerelease":false,"assets":[{"name":"latest.json","url":"https://example.invalid/latest.json"}]}]'
expect_preflight_success 'build=true' "$history" absent "$target" "$temp_dir/prior-latest.json"
printf '%s\n' '{"version":"2026.7.28-1"}' > "$temp_dir/newer-latest.json"
advanced_history='[{"tag_name":"v2026.7.28-1","target_commitish":"newer","draft":false,"prerelease":false,"assets":[{"name":"latest.json","url":"https://example.invalid/latest.json"}]}]'
expect_preflight_failure "$advanced_history" absent "$target" "$temp_dir/newer-latest.json"

# Prove rejection assertions fail closed: an always-success preflight mutant
# must make the negative-test helper fail, regardless of its output text.
if (
  preflight_command='printf "%s\n" "build=true" >> "$GITHUB_OUTPUT"'
  expect_preflight_failure '[]' absent
); then
  printf '%s\n' 'Negative preflight tests did not detect an always-success mutant.' >&2
  exit 1
fi

test ! -e "$project/published-release"
test ! -e "$project/published-latest.json"
