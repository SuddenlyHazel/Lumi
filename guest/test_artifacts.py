"""Offline checks for generated files, invalid manifests and interrupted restores."""
import json
import os
import subprocess
from unittest.mock import patch

import artifacts
import project
from test_project import DraftFixture


class Artifacts(DraftFixture):
    def test_invalid_declarations(self):
        self.assertEqual(artifacts.configuration({}), (None, []))
        for config in [
            {"build": "make"}, {"build": "", "artifacts": ["file"]},
            {"build": None, "artifacts": ["bin"]}, {"artifacts": "bin"},
            {"artifacts": []}, {"artifacts": ["a/b", "a/"]}, {"artifacts": ["a/", "a"]},
        ]:
            with self.subTest(config=config), self.assertRaises(ValueError):
                artifacts.configuration(config)
        for name in [None, "", ".", "..", "/data/file", "a//b", "a/./b", "x/../y",
                     "lumi.json", ".git", ".GIT/config", "foo/.env", ".env.local", ".ssh/id_rsa",
                     "private.key", "local.sqlite3", "secrets.json", "a\nfile", "a\\b"]:
            with self.subTest(name=name), self.assertRaises(ValueError):
                artifacts.configuration({"artifacts": [name]})

    def test_unsafe_output_is_rejected_before_export(self):
        self.write({"secret.txt": "secret"})
        for command in [
            "ln -s /data dist", "mkdir dist; ln -s /data/tasks dist/link",
            "mkdir dist; ln -s ../../data/tasks dist/link", "mkdir dist; ln -s link dist/link",
            "mkdir dist; touch dist/file; ln -s ../../release/dist/file dist/link",
            "mkdir dist; ln -s ../secret.txt dist/link", "mkfifo dist",
        ]:
            config = {"build": command, "artifacts": ["dist"]}
            saved = self.finish({"lumi.json": json.dumps(config)})
            with self.subTest(command=command), self.assertRaises((ValueError, OSError, RuntimeError)):
                project.operation("export", saved)
        (self.live / "dist").symlink_to(self.data)
        saved = self.finish({"lumi.json": '{"artifacts":["dist/tasks"]}'})
        with self.assertRaises((ValueError, OSError, subprocess.CalledProcessError)):
            project.operation("export", saved)
        self.assertEqual(self.record.read_text(), "One")

    def test_build_and_output_limits(self):
        state = self.finish({"lumi.json": '{"artifacts":["bin"],"build":"sleep 30"}'})
        with patch.object(artifacts, "BUILD_TIMEOUT", 0.05), self.assertRaises(subprocess.TimeoutExpired):
            project.operation("export", state)
        state = self.finish({"lumi.json": '{"artifacts":["bin"]}', "bin/a": "text", "bin/b": "text"})
        for key in ["MAX_BYTES", "MAX_ENTRIES"]:
            with patch.object(artifacts, key, 2), self.assertRaises(ValueError):
                project.operation("export", state)

    def test_rebuild_on_restore_and_recover_outputs_if_save_is_lost(self):
        command = "mkdir -p out/bin; cp version out/bin/app; chmod +x out/bin/app"
        config = json.dumps({"build": command, "artifacts": ["out/bin/app"]})
        one = self.finish({"version": "one", "lumi.json": config})
        two = self.finish({"version": "two", "out/bin/app": "two", "out/private": "keep"})
        self.assertNotIn("out/bin/app", project.tracked())
        self.assertIn("out/private", project.tracked())
        binary = self.live / "out/bin/app"
        self.restore(two, one)
        self.assertEqual(binary.read_text(), "one")
        self.assertTrue(os.access(binary, os.X_OK))
        project.operation("sync", two)
        self.assertEqual(binary.read_text(), "two")
        self.assertEqual((self.live / "out/private").read_text(), "keep")
        self.assertEqual(project.git("status", "--porcelain", "--untracked-files=no"), "")
        self.assertEqual(self.record.read_text(), "One")

    def test_bad_build_leaves_the_previous_draft_runnable(self):
        config = {"build": "exit 1", "artifacts": ["out/"]}
        broken = self.finish({"lumi.json": json.dumps(config)})
        config["build"] = "mkdir out"
        saved = self.finish({"lumi.json": json.dumps(config), "out/app": "good"})
        with self.assertRaises(ValueError):
            self.restore(saved, broken)
        self.assertEqual((self.live / "out/app").read_text(), "good")
        self.assertEqual(project.git("rev-parse", "HEAD"), saved["commit"])

    def test_removed_output_declaration_does_not_commit_leftover_binaries(self):
        self.finish({"lumi.json": '{"artifacts":["bin/tool[1]","assets/"]}',
                     "bin/tool[1]": "binary", "bin/tool1": "keep", "assets/site": "generated"})
        self.finish({"lumi.json": "{}"})
        self.assertEqual(project.tracked(), ["bin/tool1", "lumi.json"])
