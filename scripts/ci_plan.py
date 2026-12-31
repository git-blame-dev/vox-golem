"""Compute validation scope and release candidates for one GitHub Actions revision."""

import json
import os
from pathlib import Path
import re
import subprocess

ALL = {"desktop", "android", "wear"}
CI_ONLY = {
    "scripts/ci_plan.py", "scripts/select-release-version.sh", "scripts/publish-android-release.sh",
    "scripts/publish-draft-release.sh", "scripts/preflight-release.sh", "scripts/android-e2e-smoke.py",
    "scripts/linux-smoke.sh", "scripts/prepare-synthetic-speech-tools.sh",
}


def platforms(path):
    if path.startswith("frontend/app/public/resources/"):
        return ALL  # Shared listening cues are also packaged by voice-android for Wear.
    if path in {"apps/desktop-tauri/src-tauri/icons/icon.svg", "apps/desktop-tauri/src-tauri/icons/icon.png"}:
        return ALL
    if path.startswith("apps/wear/"):
        return {"wear"}
    if path.startswith("frontend/app/") or path in {"bun.lock", "package.json", "tsconfig.base.json"}:
        return {"desktop", "android"}
    if path.startswith(("apps/android-tauri/", "scripts/android-version-code.sh", "scripts/sign-android-apk.sh")):
        return {"android"}
    if path.startswith(("scripts/prepare-android-capture.py", "scripts/generate-mobile-cues.py",
                        "crates/assistant-android/", "crates/assistant-plugin/", "crates/capture-android/",
                        "crates/capture-plugin/", "crates/voice-android/", "crates/wear-assistant-native/")):
        return {"android", "wear"}
    if path.startswith(("apps/desktop-tauri/", "crates/audio/", "crates/model/", "scripts/windows-cross/",
                        "scripts/prepare-tauri-windows-resources.sh", "scripts/customize-windows-nsis-template.py",
                        "scripts/prepare-update-appdir.sh", "scripts/prepare-tauri-bundler-tool.sh",
                        "scripts/finalize-release-assets.sh", "scripts/generate-update-manifest.sh")):
        return {"desktop"}
    return ALL


def validation_only(path):
    parts = path.split("/")
    name = parts[-1]
    return (path.startswith(("tools/", ".github/")) or path in CI_ONLY
            or any(part in {"test", "tests", "androidTest", "benchmark", "benchmarkTest", "examples"} for part in parts)
            or name.startswith(("test-", "test_", "benchmark-"))
            or name.endswith(("_test.rs", "_tests.rs"))
            or re.search(r"\.(?:test|spec)\.[^.]+$", name))


def impact(base, target, *, release=False):
    if not base or not base.strip("0"):
        return ALL.copy()
    diff = subprocess.check_output(["git", "diff", "--no-renames", "--name-only", "-z", base, target, "--"])
    affected = set()
    for raw in diff.split(b"\0"):
        path = os.fsdecode(raw)
        if not path or path.startswith("docs/") or path.endswith((".md", ".mdx")):
            continue
        if release and validation_only(path):
            continue
        affected.update(platforms(path))
    return affected


def plan():
    env = os.environ
    target = env["GITHUB_SHA"]
    event = env["GITHUB_EVENT_NAME"]
    try:
        checks = impact(env.get("BASE_SHA"), target)
    except subprocess.CalledProcessError:
        # A force push can make the prior tip unreachable. Still validate the entire revision.
        checks = ALL.copy()

    versions = {"desktop": "", "android": ""}
    if env["GITHUB_REF"] == "refs/heads/main" and event in ("push", "workflow_dispatch"):
        repo = env["GITHUB_REPOSITORY"]
        head = subprocess.check_output(["gh", "api", f"repos/{repo}/commits/main", "--jq", ".sha"], text=True).strip()
        if target == head:
            for channel in versions:
                if channel == "android" and env.get("ANDROID_RELEASE_ENABLED") != "true":
                    continue
                result = subprocess.check_output(
                    [Path(__file__).with_name("select-release-version.sh"), repo, target],
                    env=dict(env, RELEASE_CHANNEL=channel, RELEASE_PLAN="1"),
                    text=True,
                )
                if result.strip():
                    candidate = json.loads(result)
                    versions[channel] = candidate["version"]
                    checks.add(channel)
                    if channel == "android" and candidate["wear"]:
                        checks.add("wear")

    if event == "workflow_dispatch":
        checks = ALL.copy()
    if "wear" in checks:
        checks.add("android")  # The paired signing check requires both build inputs.
    return {
        "desktop": "desktop" in checks,
        "phone": "android" in checks,
        "wear": "wear" in checks,
        "test": bool(checks),
        "desktop_version": versions["desktop"],
        "phone_version": versions["android"],
    }


if __name__ == "__main__":
    for key, value in plan().items():
        print(f"{key}={str(value).lower()}")
