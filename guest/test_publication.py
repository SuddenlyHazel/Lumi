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
