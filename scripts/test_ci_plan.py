"""Exercise the real planner, selector and Git history against synthetic release metadata."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class PlanTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "-q")
        self.base = self.change("README.md")
        self.desktop = "v2026.9.17-1"
        self.phone = "mobile-v2026.9.17-2"
        for tag in (self.desktop, self.phone):
            self.git("tag", tag)
        gh = self.root / "gh"
        gh.write_text("""#!/bin/sh
case "$*" in
  *commits/main*) echo "${HEAD_SHA:-$GITHUB_SHA}" ;;
  *releases*) echo "$RELEASES" ;;
  *) exit 1 ;;
esac
""")
        gh.chmod(0o755)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def change(self, path):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text("fixture")
        self.git("add", path)
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def check(self, checks, releases=(), **overrides):
        tags = overrides.pop("tags", (self.desktop, self.phone))
        env = dict(PATH=f"{self.root}:{os.environ['PATH']}", GITHUB_SHA=self.git("rev-parse", "HEAD"),
                   GITHUB_REF="refs/heads/main", GITHUB_EVENT_NAME="push", GITHUB_REPOSITORY="test/repo",
                   BASE_SHA=self.base, ANDROID_RELEASE_ENABLED="true",
                   RELEASES="\n".join(json.dumps(dict(tag_name=tag, target_commitish=self.base,
                                                      draft=False, prerelease=False)) for tag in tags))
        output = subprocess.check_output([sys.executable, Path(__file__).resolve().with_name("ci_plan.py")],
                                         cwd=self.root, env=env | overrides, text=True)
        result = dict(line.split("=", 1) for line in output.splitlines())
        for name in ("desktop", "phone", "wear"):
            self.assertEqual(result[name], str(name in checks).lower(), result)
        self.assertEqual(result["test"], str(bool(checks)).lower(), result)
        for name in ("desktop", "phone"):
            self.assertEqual(bool(result[f"{name}_version"]), name in releases, result)

    def test_shared_listening_cue(self):
        self.change("frontend/app/public/resources/start-listening.wav")
        self.check(["desktop", "phone", "wear"], ["desktop", "phone"])

    def test_shared_ui(self):
        self.change("frontend/app/src/ui.tsx")
        self.check(["desktop", "phone"], ["desktop", "phone"])
        self.check(["desktop", "phone"], ["desktop"], ANDROID_RELEASE_ENABLED="false")
        self.check(["desktop", "phone"], HEAD_SHA=self.base)
        self.check(["desktop", "phone"], GITHUB_EVENT_NAME="pull_request")

    def test_pending_paired_release_survives_docs_push(self):
        previous = self.change("crates/voice-android/src/main/Audio.kt")
        self.change("docs/example.md")
        self.check(["phone", "wear"], ["phone"], BASE_SHA=previous)

    def test_new_android_tag_supersedes_legacy_baseline(self):
        previous = self.change("crates/voice-android/src/main/Audio.kt")
        current = "v2026.9.18-1-android"
        self.git("tag", current)
        self.change("apps/android-tauri/src-tauri/src/lib.rs")
        self.check(["phone"], ["phone"], BASE_SHA=previous, tags=[self.desktop, current, self.phone])

    def test_docs_and_first_android_release(self):
        self.change("docs/example.md")
        self.check([])
        self.check(["phone", "wear"], ["phone"], tags=[self.desktop])
        self.check(["desktop", "phone", "wear"], GITHUB_EVENT_NAME="workflow_dispatch")

    def test_wear_only_requires_pair_but_no_publication(self):
        self.change("apps/wear/src/main/Watch.kt")
        self.check(["phone", "wear"])

    def test_validation_only(self):
        self.change("frontend/app/src/ui.test.tsx")
        self.check(["desktop", "phone"])
        self.change(".github/workflows/ci.yml")
        self.check(["desktop", "phone", "wear"])

    def test_unknown_inputs_are_conservative(self):
        self.change("new-build-file")
        self.check(["desktop", "phone", "wear"], ["desktop", "phone"])


if __name__ == "__main__":
    unittest.main()
