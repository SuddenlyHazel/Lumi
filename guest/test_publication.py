"""Publish and reopen real Git repositories in two disposable workspaces."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess
from unittest.mock import patch

import project
import publication
from test_project import DraftFixture


class Publication(DraftFixture):
    def setUp(self):
        super().setUp()
        self.initial = self.finish({"index.html": "Before"})
        self.base = self.initial["commit"]
        self.published = self.live.parent / "published"
        self.records = self.live.parent / "published-data"
        self.records.mkdir()
        self.packages = self.live.parent / "published-venv"
        self.packages.mkdir()
        self.refresh.reset_mock()

    def release(self, state):
        with ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.enter_context(patch.multiple(project, ROOT=self.published, DATA=self.records,
                                               VENV=self.packages))
            return project.operation("release", state)

    def install(self, export, previous=None):
        return self.release({**export, "previous": previous})

    def published_git(self, *args):
        return project.git("-C", str(self.published), *args)

    def test_release_only_copies_the_saved_tree(self):
        blob = b"\0" + os.urandom(256 * 1024)
        self.write({"run": "#!/bin/sh\n", ".env": "private", "node_modules/example": "private"})
        (self.live / "run").chmod(0o755)
        state = self.finish({"index.html": "Published", "photo.png": blob})
        self.write({"index.html": "Work in progress", "other.txt": "private"})
        export = project.operation("export", state)
        self.assert_live(state["commit"], "Work in progress")
        self.assertEqual(project.git("for-each-ref", "refs/lumi/export/"), "")
        self.assertEqual(self.install(export), {"commit": export["commit"]})
        self.refresh.assert_called_with("publish")
        self.assertEqual((self.published / "index.html").read_text(), "Published")
        self.assertEqual((self.published / "photo.png").read_bytes(), blob)
        self.assertTrue(os.access(self.published / "run", os.X_OK))
        for private in ("node_modules", ".env", "other.txt"):
            self.assertFalse((self.published / private).exists())
        self.assertFalse((self.records / "tasks").exists())
        self.assertEqual(self.published_git("rev-list", "--count", "HEAD"), "1")
        for oid in (self.base, state["commit"]):
            with self.assertRaises(subprocess.CalledProcessError):
                self.published_git("cat-file", "-e", oid)

    def test_publish_preserves_records_and_recovers_unacknowledged_update(self):
        script = "mkdir -p node_modules; cat index.html >> node_modules/builds"
        state = self.finish({"index.html": "One", "lumi.json": json.dumps({"install": script})})
        first = self.install(project.operation("export", state))
        record = self.records / "tasks"
        record.write_text("Shared")
        builds = self.published / "node_modules/builds"
        self.assertEqual(builds.read_text(), "One")
        self.assertEqual(self.release(first), first)
        self.refresh.assert_called_with()
        self.assertEqual(builds.read_text(), "One")

        second = project.operation("export", self.finish({"index.html": "Two"}))
        self.install(second, first["commit"])
        self.assertEqual(builds.read_text(), "OneTwo")
        self.assertEqual(record.read_text(), "Shared")
        self.assertEqual(self.record.read_text(), "One")
        # The host transaction failed. Only the previous release ID survives.
        self.release(first)
        self.assertEqual((self.published / "index.html").read_text(), "One")
        self.assertEqual(builds.read_text(), "One")
        self.assertEqual(record.read_text(), "Shared")

    def test_published_refs_survive_gc_without_the_draft_or_a_bundle(self):
        first = self.install(project.operation("export", self.initial))
        second = self.install(project.operation("export", self.finish({"index.html": "Two"})),
                              first["commit"])
        self.published_git("reflog", "expire", "--expire=now", "--all")
        self.published_git("gc", "--prune=now")
        (self.live / ".git").rename(self.data / "unavailable")
        with patch.object(publication, "_bundle", side_effect=AssertionError("unexpected transfer")):
            for receipt, expected in ((first, "Before"), (second, "Two")):
                ref = "refs/lumi/releases/" + receipt["commit"]
                self.assertEqual(self.published_git("rev-parse", ref), receipt["commit"])
                self.release(receipt)
                self.assertEqual((self.published / "index.html").read_text(), expected)

    def test_missing_release_preserves_existing_disk(self):
        first = self.install(project.operation("export", self.initial))
        with self.assertRaises(project.MissingSource):
            self.release({"commit": "0" * 40})
        self.assertEqual(self.published_git("rev-parse", "HEAD"), first["commit"])
        (self.published / ".git").rename(self.records / "unavailable")
        with self.assertRaises(project.MissingSource):
            self.release(first)
        self.assertFalse((self.published / ".git").exists())
        self.assertEqual((self.published / "index.html").read_text(), "Before")

    def test_export_rejects_missing_source_empty_entrypoint_and_gitlinks(self):
        with self.assertRaises(project.MissingSource):
            project.operation("export", {"commit": "0" * 40})
        # Only the saved tree can make this version eligible.
        with self.assertRaisesRegex(ValueError, "entry point"):
            project.operation("export", {"commit": self.baseline})
        project.git("update-index", "--add", "--cacheinfo", "160000", self.base, "nested")
        project.git("commit", "-qm", "Reference another repository")
        with self.assertRaisesRegex(ValueError, "submodule"):
            project.operation("export", {"commit": project.git("rev-parse", "HEAD")})

    def test_failed_transfer_cleans_up_and_preserves_previous_release(self):
        with patch.object(publication, "_bundle", side_effect=TimeoutError):
            with self.assertRaises(TimeoutError):
                project.operation("export", self.initial)
        self.assertEqual(project.git("for-each-ref", "refs/lumi/export/"), "")
        export = project.operation("export", self.initial)
        first = self.install(export)
        with self.assertRaisesRegex(ValueError, "Invalid published"):
            self.install({**export, "commit": "0" * 40}, first["commit"])
        self.assertEqual(self.published_git("rev-parse", "HEAD"), first["commit"])
        self.assertEqual(list(self.live.parent.rglob("*.bundle")), [])

    def test_failed_publish_restores_last_code_and_dependencies(self):
        first = project.operation("export", self.initial)
        broken = self.finish({"index.html": "Broken", "lumi.json": json.dumps({
            "install": "mkdir -p node_modules; touch node_modules/bad",
            "start": "exit 1",
        })})
        second = project.operation("export", broken)
        self.install(first)
        self.refresh.side_effect = project.LaunchError()
        with self.assertRaises(project.LaunchError):
            self.install(second, first["commit"])
        self.assertEqual((self.published / "index.html").read_text(), "Before")
        self.assertFalse((self.published / "node_modules/bad").exists())
        self.assertFalse((self.published / "lumi.json").exists())
        self.assert_live(broken["commit"], "Broken")

    def test_build_only_packages_declared_outputs_of_the_saved_tree(self):
        config = {"build": """
            set -e
            mkdir -p target/release site/dist/sub/empty
            cp index.html target/release/server
            chmod +x target/release/server
            echo changed > index.html
            echo '{}' > lumi.json
            echo tmp > target/release/cache
            printf '\\000ok' > site/dist/sub/file
            ln -s sub/file site/dist/link
            echo private > site/dist/.env
            mkdir site/dist/.git
            echo private > site/dist/.git/config
        """, "artifacts": ["target/release/server", "site/dist/"]}
        saved = self.finish({"index.html": "Saved", "lumi.json": json.dumps(config),
                             "target/other": "cache", "site/dist/obsolete": "old"})
        self.write({"index.html": "Changed", "lumi.json": "{}", "target/release/server": "Old"})
        export = project.operation("export", saved)
        self.assert_live(saved["commit"], "Changed")
        self.assertEqual((self.live / "target/release/server").read_text(), "Old")
        self.assertEqual(project.tracked(), ["index.html", "lumi.json"])
        self.assertFalse(project.has_commit(export["commit"]))
        self.install(export)
        binary = self.published / "target/release/server"
        self.assertTrue(os.access(binary, os.X_OK))
        self.assertEqual(binary.read_text(), "Saved")
        self.assertEqual((self.published / "index.html").read_text(), "Saved")
        self.assertEqual(json.loads((self.published / "lumi.json").read_text()), config)
        dist = self.published / "site/dist"
        self.assertEqual((dist / "link").read_bytes(), b"\0ok")
        self.assertTrue((dist / "sub/empty").is_dir())
        for name in ("site/dist/obsolete", "site/dist/.env", "site/dist/.git", "target/release/cache"):
            self.assertFalse((self.published / name).exists())

    def test_prebuilt_folders_are_replaced_and_can_roll_back(self):
        config = json.dumps({"artifacts": ["bin/my tool", "assets/"]})
        saved = self.finish({"lumi.json": config, "bin/my tool": "one",
                             "assets/sub/obsolete": "old", "assets/.gitignore": "*"})
        self.assertEqual(project.tracked(), ["index.html", "lumi.json"])
        first = self.install(project.operation("export", saved))
        dist = self.published / "assets"
        (dist / "untracked").write_text("stale")
        self.assertEqual((dist / "sub/obsolete").read_text(), "old")
        (self.live / "assets/sub/obsolete").unlink()
        self.write({"bin/my tool": "two", "assets/new": "fresh"})
        second = self.install(project.operation("export", saved), first["commit"])
        self.assertFalse((dist / "untracked").exists())
        self.assertFalse((dist / "sub/obsolete").exists())
        self.assertEqual((self.published / "bin/my tool").read_text(), "two")
        self.assertEqual((dist / "new").read_text(), "fresh")
        self.release(first)
        self.assertFalse((dist / "new").exists())
        self.assertEqual((dist / "sub/obsolete").read_text(), "old")
        self.release(second)
        self.assertFalse((dist / "sub/obsolete").exists())
        self.assertEqual((dist / "new").read_text(), "fresh")
        self.install(project.operation("export", self.initial), second["commit"])
        self.assertFalse(dist.exists())

    def test_missing_or_failed_build_cannot_reuse_stale_outputs(self):
        self.write({"dist/server": "stale"})
        for command in ["true", "echo error >&2; exit 1"]:
            state = self.finish({"lumi.json": json.dumps({"build": command, "artifacts": ["dist/server"]})})
            with self.assertRaises((ValueError, FileNotFoundError)):
                project.operation("export", state)
            self.assertTrue((self.data / "lumi-build.log").read_text())
            self.assertEqual((self.live / "dist/server").read_text(), "stale")

    def test_empty_artifact_folder_survives_a_cold_start(self):
        saved = self.finish({"lumi.json": '{"build":"mkdir empty","artifacts":["empty/"]}'})
        accepted = self.install(project.operation("export", saved))
        empty = self.published / "empty"
        empty.rmdir()
        self.release(accepted)
        self.assertTrue(empty.is_dir())

    def test_rejected_update_restores_binary_and_drops_candidate_assets(self):
        config = {"artifacts": ["bin/tool", "dist/"]}
        saved = self.finish({"lumi.json": json.dumps(config), "bin/tool": "original",
                             "dist/version": "one"})
        first = self.install(project.operation("export", saved))
        self.write({"bin/tool": "candidate", "dist/extra": "extra"})
        second = project.operation("export", saved)
        self.refresh.side_effect = project.LaunchError()
        with self.assertRaises(project.LaunchError):
            self.install(second, first["commit"])
        self.assertEqual((self.published / "bin/tool").read_text(), "original")
        self.assertFalse((self.published / "dist/extra").exists())

    def test_tracked_prebuilt_files_must_match_the_selected_version(self):
        self.finish({"assets/template": "saved"})
        selected = self.finish({"lumi.json": '{"artifacts":["assets/"]}'})
        self.write({"assets/template": "unsaved"})
        with self.assertRaises(subprocess.CalledProcessError):
            project.operation("export", selected)
