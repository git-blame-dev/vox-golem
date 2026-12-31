#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  printf 'usage: %s REPOSITORY TARGET_SHA [UTC_DATE]\n' "$0" >&2
  exit 2
fi

repository=$1
target_sha=$2
release_date=${3:-$(date -u '+%Y.%-m.%-d')}
channel=${RELEASE_CHANNEL:-desktop}
case "$channel" in desktop|android) ;; *) printf 'Unsupported release channel: %s\n' "$channel" >&2; exit 2 ;; esac
releases_file=$(mktemp)
trap 'rm -f "$releases_file"' EXIT

if ! gh api --paginate "repos/$repository/releases?per_page=100" --jq '.[]' > "$releases_file"; then
  printf 'could not query GitHub releases for version selection\n' >&2
  exit 1
fi

python3 -B - "$releases_file" "$target_sha" "$release_date" "$channel" "$(dirname "$0")" <<'PY'
import datetime
import json
import os
import pathlib
import re
import subprocess
import sys

source, target_sha, release_date, channel, scripts = sys.argv[1:]
date_match = re.fullmatch(r"(\d{4})\.([1-9]\d?)\.([1-9]\d?)", release_date)
if not date_match:
    raise SystemExit(f"release date is not canonical: {release_date}")
year, month, day = map(int, date_match.groups())
try:
    datetime.date(year, month, day)
except ValueError as error:
    raise SystemExit(f"release date is invalid: {error}")

android = channel == "android"
canonical = re.compile(r"(\d{4})\.([1-9]\d?)\.([1-9]\d?)-([1-9]\d*)")
seen_versions = set()
reserved_ordinals = []
same_source = []
published = {}

for line_number, line in enumerate(pathlib.Path(source).read_text().splitlines(), 1):
    if not line.strip():
        continue
    try:
        release = json.loads(line)
    except json.JSONDecodeError as error:
        raise SystemExit(f"invalid GitHub release response on line {line_number}: {error}")
    if not isinstance(release, dict):
        raise SystemExit(f"invalid GitHub release response on line {line_number}")

    tag = release.get("tag_name", "")
    if not isinstance(tag, str):
        raise SystemExit(f"invalid release tag metadata on line {line_number}")
    if android and tag.startswith("mobile-v"):
        version = tag.removeprefix("mobile-v")
    elif android and tag.startswith("v") and tag.endswith("-android"):
        version = tag[1:].removesuffix("-android")
    elif not android and tag.startswith("v"):
        version = tag[1:]
    else:
        continue
    match = canonical.fullmatch(version)
    if not match:
        legacy = re.fullmatch(r"mobile-v(\d+)\.(\d+)\.(\d+)", tag) if android else None
        if legacy and release.get("draft") is False and release.get("prerelease") is False:
            published[version] = ((*map(int, legacy.groups()), 0), tag)
        continue
    tag_year, tag_month, tag_day = map(int, match.groups()[:3])
    try:
        datetime.date(tag_year, tag_month, tag_day)
    except ValueError as error:
        raise SystemExit(f"invalid calendar release tag {tag}: {error}")
    if version in seen_versions:
        raise SystemExit(f"GitHub returned duplicate releases for {tag}")
    seen_versions.add(version)

    target = release.get("target_commitish", "")
    if not isinstance(target, str) or not target:
        raise SystemExit(f"invalid release target metadata for {tag}")
    if not isinstance(release.get("draft"), bool) or not isinstance(release.get("prerelease"), bool):
        raise SystemExit(f"invalid release state metadata for {tag}")

    if not release["draft"] and not release["prerelease"]:
        published[version] = (tuple(map(int, match.groups())), tag)

    tag_date = ".".join(match.groups()[:3])
    if tag_date == release_date:
        reserved_ordinals.append(int(match.group(4)))
    if target == target_sha:
        same_source.append((version, release["prerelease"], tag))

latest = max(published, key=published.get, default="")
planning = os.environ.get("RELEASE_PLAN") == "1"
require_wear = True
if (planning or os.environ.get("RELEASE_IF_CHANGED") == "1") and published:
    _, baseline_tag = published[latest]
    baseline = f"refs/tags/{baseline_tag}^{{commit}}"
    subprocess.run(["git", "merge-base", "--is-ancestor", baseline, target_sha], check=True)
    sys.path.insert(0, scripts)
    from ci_plan import impact
    affected = impact(baseline, target_sha, release=True)
    require_wear = "wear" in affected
    if channel not in affected:
        print(f"No release changes since {baseline_tag}.", file=sys.stderr)
        sys.exit(0)

if len(same_source) > 1:
    raise SystemExit(f"multiple releases target source {target_sha}")
if same_source:
    version, prerelease, tag = same_source[0]
    if prerelease:
        raise SystemExit(f"canonical release {tag} for source {target_sha} is a prerelease")
else:
    version = f"{release_date}-{max(reserved_ordinals, default=0) + 1}"
    tag = f"v{version}-android" if android else f"v{version}"

candidate = os.environ.get("ANDROID_PUBLISH_VERSION")
if planning:
    print(json.dumps({"version": version, "wear": require_wear}))
elif android and candidate:
    existing = published[candidate][1] if candidate in published else ""
    print(json.dumps({"tag": tag, "latest": latest, "existing": existing}))
else:
    print(version)
PY
