"""Offline checks for direct Pi edits and version recovery in one project."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import project


class DraftFixture(unittest.TestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        home = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        stack.callback(os.chdir, Path.cwd())
        stack.enter_context(patch.dict(os.environ, HOME=str(home), GIT_CONFIG_NOSYSTEM="1",
                                      npm_config_offline="true"))
        self.live = home / "workspace"
        self.data = home / "data"
        self.data.mkdir()
        self.record = self.data / "tasks"
        self.record.write_text("One")
        self.venv = home / "venv"
        self.venv.mkdir()
        stack.enter_context(patch.multiple(project, ROOT=self.live, DATA=self.data, VENV=self.venv))
        self.refresh = stack.enter_context(patch.object(project, "refresh"))
        self.baseline = project.operation("sync", {"commit": None, "create": True})["commit"]
        self.base = self.baseline

    def write(self, files):
        for name, content in files.items():
            path = self.live / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content if isinstance(content, bytes) else content.encode())

    def finish(self, files):
        self.write(files)
        return project.operation("finish", {"base": self.base})

    def restore(self, current, target):
        return project.operation("restore", {
            "commit": current["commit"], "targetCommit": target["commit"]
        })

    def assert_live(self, commit, html):
        self.assertEqual(project.git("rev-parse", "HEAD"), commit)
        self.assertEqual((self.live / "index.html").read_text(), html)

    def prune_unreferenced(self):
        project.git("reflog", "expire", "--expire=now", "--all")
        project.git("gc", "--prune=now")


class NewProject(DraftFixture):
    def test_only_first_sync_can_initialize_a_repository(self):
        (self.live / ".git").rename(self.data / "before")
        for action, state in (
            ("sync", {"commit": None}),
            ("sync", {"commit": None, "create": False}),
            ("sync", {"commit": self.baseline, "create": True}),
            ("begin", {"commit": None, "create": True}),
        ):
            with self.subTest(action=action, state=state), self.assertRaises(project.MissingSource):
                project.operation(action, state)
            self.assertFalse((self.live / ".git").exists())
        self.write({"index.html": "Unregistered files"})
        with self.assertRaises(project.MissingSource):
            project.operation("sync", {"commit": None, "create": True})
        self.assertEqual((self.live / "index.html").read_text(), "Unregistered files")

    def test_retry_first_boot_after_interruption_before_baseline_ref(self):
        (self.live / ".git").rename(self.data / "before")
        git = project.git

        def interrupt(*args):
            if "update-ref" in args:
                raise InterruptedError()
            return git(*args)

        first_boot = {"commit": None, "create": True}
        with patch.object(project, "git", interrupt), self.assertRaises(InterruptedError):
            project.operation("sync", first_boot)
        self.assertFalse((self.live / ".git").exists())
        baseline = project.operation("sync", first_boot)
        self.assertEqual(project.git("rev-parse", project.BASELINE), baseline["commit"])
        self.assertEqual(project.git("status", "--porcelain"), "")
        self.assertEqual(project.operation("sync", {"commit": None, "create": False}), baseline)

    def test_initial_question_keeps_empty_baseline(self):
        self.assertEqual(project.operation("begin", {"commit": None})["base"], self.baseline)
        self.assertEqual(self.finish({}), {
            "commit": self.baseline, "baseCommit": self.baseline, "ready": False, "summary": "",
            "services": {},
        })
        self.refresh.assert_not_called()

    def test_initial_edit_interrupted_before_finish(self):
        self.write({"index.html": "Draft", "picture.png": b"\0PNG"})
        state = project.operation("sync", {"commit": None})
        self.assertEqual(state["commit"], self.baseline)
        self.assertFalse((self.live / "index.html").exists())
        self.assertFalse((self.live / "picture.png").exists())
        ref = project.git("for-each-ref", "--format=%(refname)", "refs/lumi/recovery/")
        self.assertEqual(project.git("show", ref + ":index.html"), "Draft")
        self.assertEqual(project.git("show", ref + ":picture.png"), "\0PNG")

    def test_first_candidate_recovers_after_rejected_save_or_lost_ack(self):
        candidate = self.finish({"index.html": "First"})
        self.assertEqual(candidate["baseCommit"], self.baseline)
        self.assertNotIn("files", candidate)
        # At this instant SQLite either still has no version, or it committed
        # the returned ID but the guest never received the acknowledgement.
        project.operation("sync", {"commit": None})
        self.assertFalse((self.live / "index.html").exists())
        self.prune_unreferenced()
        project.operation("sync", {"commit": candidate["commit"]})
        self.assert_live(candidate["commit"], "First")

    def test_first_binary_only_edit_is_saved(self):
        state = self.finish({"image.png": b"\0binary"})
        self.assertNotEqual(state["commit"], state["baseCommit"])
        self.assertFalse(state["ready"])
        project.operation("sync", {"commit": state["commit"]})
        self.assertEqual((self.live / "image.png").read_bytes(), b"\0binary")


class Project(DraftFixture):
    def setUp(self):
        super().setUp()
        self.initial = self.finish({"index.html": "Before"})
        self.base = self.initial["commit"]
        self.refresh.reset_mock()

    def test_sync_reopens_the_saved_commit_without_exporting_files(self):
        self.assertEqual(project.operation("sync", self.initial), {"commit": self.base})
        self.assertEqual(set(self.initial), {"baseCommit", "commit", "ready", "summary", "services"})
        self.assertTrue(self.initial["ready"])
        self.assert_live(self.base, "Before")

    def test_receipts_follow_the_committed_services_across_edits_and_restore(self):
        declarations = {
            "imports": {"weather": {"project": "a" * 52, "service": "forecast",
                                    "protocol": "tcp", "port": 19000}},
            "exports": {"readings": {"protocol": "udp", "port": 9001}},
        }
        config = {"jobs": ["python collector.py"], "start": "node app.js", **declarations}
        saved = self.finish({"lumi.json": json.dumps(config)})
        self.assertEqual(saved["services"], declarations)
        self.base = saved["commit"]
        self.assertEqual(self.finish({})["services"], declarations)
        self.write({"lumi.json": "{}"})
        self.assertEqual(project.turn_result(self.base, self.base)["services"], declarations)
        removed = self.finish({})
        self.assertEqual(removed["services"], {})
        self.assertEqual(self.restore(removed, saved)["services"], declarations)

    def test_invalid_manifest_disables_services_without_blocking_a_save(self):
        for bad in ('{', '[]', b'\xff', '{"exports":{},"exports":{}}',
                    '{"imports":{"a":{},"a":{}}}', '{"exports":NaN}', '{"exports":1e309}',
                    r'{"exports":"\ud800"}', '{"imports":' + '[' * 1500 + ']' * 1500 + '}',
                    '{"exports":{"a":{"port":9000.0}}}',
                    '{"imports":{"a":{"port":' + '9' * 400 + '}}}',
                    '{"imports":' + '{"k":' * 150 + '}' * 151,
                    json.dumps({"imports": "x" * project.MAX_SERVICE_BYTES})):
            with self.subTest(sample=str(bad)[:50]):
                receipt = self.finish({"lumi.json": bad})
                self.assertIsNone(receipt["services"])
                self.assertEqual(project.git("rev-parse", "HEAD"), receipt["commit"])

    def test_manifest_size_and_file_type_are_checked_before_reading_services(self):
        large = self.finish({"lumi.json": " " * project.MAX_MANIFEST_BYTES + "{}"})
        (self.live / "lumi.json").unlink()
        (self.live / "lumi.json").symlink_to(self.record)
        linked = self.finish({})
        with patch.object(project, "git", wraps=project.git) as git:
            for state in (large, linked):
                self.assertIsNone(project.service_config(state["commit"]))
            self.assertTrue(all(call.args[0] == "ls-tree" for call in git.call_args_list))

    def test_missing_repository_does_not_replace_worktree(self):
        (self.live / ".git").rename(self.data / "before")
        with self.assertRaises(project.MissingSource):
            project.operation("sync", self.initial)
        self.assertFalse((self.live / ".git").exists())
        self.assertEqual((self.live / "index.html").read_text(), "Before")

    def test_missing_commit_preserves_live_files_and_git_history(self):
        self.write({"index.html": "Unfinished"})
        missing = {"commit": "f" * 40}
        with self.assertRaises(project.MissingSource):
            project.operation("sync", missing)
        with self.assertRaises(project.MissingSource):
            self.restore(self.initial, missing)
        self.assert_live(self.base, "Unfinished")
        self.assertFalse(project.git("for-each-ref", "refs/lumi/recovery/"))
        self.refresh.assert_not_called()

    def test_missing_blob_does_not_get_recreated_from_live_source(self):
        blob = project.git("rev-parse", "HEAD:index.html")
        obj = self.live / ".git/objects" / blob[:2] / blob[2:]
        obj.unlink()
        with self.assertRaises(project.MissingSource):
            project.operation("sync", self.initial)
        self.assertFalse(obj.exists())
        self.assert_live(self.base, "Before")

    def test_ack_lost_after_guest_rolls_back(self):
        candidate = self.finish({"index.html": "Next"})
        project.operation("rollback", {"base": self.base})
        self.assert_live(self.base, "Before")
        self.prune_unreferenced()
        project.operation("sync", candidate)
        self.assert_live(candidate["commit"], "Next")

    def test_restore_after_history_rewrite_and_gc(self):
        latest = self.finish({"index.html": "Next"})
        project.git("reset", "--hard", self.baseline)
        self.prune_unreferenced()
        project.operation("sync", latest)
        self.assert_live(latest["commit"], "Next")
        restored = self.restore(latest, self.initial)
        self.assert_live(restored["commit"], "Before")

    def test_restoring_an_earlier_version_with_matching_contents_advances_history(self):
        latest = self.finish({"index.html": "Next"})
        restored = self.restore(latest, self.initial)
        repeated = self.restore(restored, self.initial)
        self.assertNotEqual(repeated["commit"], restored["commit"])
        self.assertEqual(project.git("rev-parse", "HEAD^"), restored["commit"])
        self.assert_live(repeated["commit"], "Before")

    def test_entry_points_must_be_committed_regular_nonempty_text(self):
        (self.live / "index.html").unlink()
        (self.live / "index.html").symlink_to(self.record)
        empty = self.finish({"lumi.json": "  \n"})
        self.assertFalse(empty["ready"])
        binary = self.finish({"lumi.json": b"\0conf"})
        self.assertFalse(binary["ready"])
        configured = self.finish({"lumi.json": "{}"})
        self.assertTrue(configured["ready"])
        self.write({"lumi.json": ""})
        self.assertTrue(project.ready(configured["commit"]))

    def test_sync_keeps_interrupted_edits_off_the_saved_branch(self):
        self.write({"index.html": "In progress"})
        project.operation("sync", self.initial)
        self.assert_live(self.base, "Before")
        ref = project.git("for-each-ref", "--format=%(refname)", "refs/lumi/recovery/")
        self.assertEqual(project.git("show", ref + ":index.html"), "In progress")

    def test_live_records_survive_binary_update_and_undo(self):
        data = b"\0" + os.urandom(256 * 1024)
        self.record.write_text("One, two")
        state = self.finish({"index.html": "After", "icon.png": data, "entrypoint": "#!/bin/sh\n"})
        self.assertNotIn("files", state)
        self.assert_live(state["commit"], "After")
        self.assertEqual((self.live / "icon.png").read_bytes(), data)
        self.assertEqual(self.record.read_text(), "One, two")
        self.refresh.assert_called_once()

        self.record.write_text("One, two, three")
        undo = self.restore(state, self.initial)
        self.assert_live(undo["commit"], "Before")
        self.assertNotEqual(undo["commit"], self.base)
        self.assertEqual(project.git("rev-parse", "HEAD^"), state["commit"])
        self.assertFalse((self.live / "icon.png").exists())
        self.assertEqual(self.record.read_text(), "One, two, three")

    def test_read_only_turn_keeps_preview_and_version(self):
        start = project.operation("begin", self.initial)
        self.write({"node_modules/temp.js": "dependency"})
        self.record.write_text("Another entry")
        viewed = project.operation("preview", start)
        self.assertEqual(viewed["stamp"], start["stamp"])
        state = self.finish({})
        self.assertEqual(state["commit"], self.base)
        self.assertNotIn("warning", state)
        self.refresh.assert_not_called()

    def test_preview_tracks_successive_edits_without_creating_commits(self):
        start = project.operation("begin", self.initial)
        for index, text in enumerate(("One", "Two", "Three"), 1):
            self.write({"index.html": text})
            changed = project.operation("preview", start)
            self.assertTrue(changed["ready"])
            self.assertNotEqual(changed["stamp"], start["stamp"])
            self.assertEqual(project.operation("preview", changed), changed)
            self.assertEqual(self.refresh.call_count, index)
            self.assert_live(self.base, text)
            start = changed

    def test_broken_backend_is_saved_with_a_warning_and_can_be_undone(self):
        start = project.operation("begin", self.initial)
        self.write({"lumi.json": '{"start":"exit 1"}', "index.html": "After"})
        self.refresh.side_effect = project.LaunchError()
        self.assertFalse(project.operation("preview", start)["ready"])
        state = self.finish({})
        self.assertIn("couldn't start", state["warning"])
        self.assert_live(state["commit"], "After")
        self.assertEqual(project.git("show", state["commit"] + ":lumi.json"), '{"start":"exit 1"}')
        self.refresh.side_effect = None
        undo = self.restore(state, self.initial)
        self.assert_live(undo["commit"], "Before")
        self.assertFalse((self.live / "lumi.json").exists())

    def test_unfinished_app_can_be_saved_without_an_entry_point(self):
        (self.live / "index.html").unlink()
        state = self.finish({"app.py": "# Draft"})
        self.assertFalse(state["ready"])
        self.assertIn("preview", state["warning"])
        self.assertNotEqual(state["commit"], self.base)

    def test_cancellation_or_host_save_failure_recovers_old_source(self):
        for completed in (False, True):
            with self.subTest(completed=completed):
                self.write({"index.html": "After"})
                if completed:
                    self.finish({})
                self.record.write_text("New live entry")
                self.refresh.reset_mock()
                project.operation("rollback", {"base": self.base})
                self.refresh.assert_called_once()
                self.assert_live(self.base, "Before")
                self.assertEqual(self.record.read_text(), "New live entry")
                self.assertTrue(project.git("for-each-ref", "refs/lumi/recovery/"))

    def test_failed_restore_preserves_current_source_and_server(self):
        state = self.finish({"index.html": "After"})
        self.refresh.reset_mock()

        def start():
            if self.refresh.call_count == 1:
                (self.live / "index.html").write_text("Rewritten by backend")
                raise project.LaunchError()
            self.assert_live(state["commit"], "After")

        self.refresh.side_effect = start
        with self.assertRaises(project.LaunchError):
            self.restore(state, self.initial)
        self.assertEqual(self.refresh.call_count, 2)
        self.assert_live(state["commit"], "After")

    def test_restore_runs_custom_install_even_from_broken_config(self):
        marker = self.venv / "version"
        config = json.dumps({"install": f"printf fixed > {marker}"})
        target = self.finish({"lumi.json": config})
        self.base = target["commit"]
        for broken in ("{", "[]", '{"install":false}'):
            with self.subTest(config=broken):
                marker.unlink(missing_ok=True)
                current = self.finish({"lumi.json": broken})
                restored = self.restore(current, target)
                self.assertEqual(project.git("show", restored["commit"] + ":lumi.json"), config)
                self.assertEqual(marker.read_text(), "fixed")
                self.base = project.operation("begin", restored)["base"]

    def test_failed_install_preserves_existing_packages(self):
        modules = self.live / "node_modules"
        modules.mkdir()
        (modules / "version").write_text("v1")
        (self.venv / "version").write_text("p1")
        command = f"echo v2 > node_modules/version && echo p2 > {self.venv}/version && exit 1"
        target = self.finish({"lumi.json": json.dumps({"install": command}), "index.html": "After"})
        with self.assertRaises(project.LaunchError):
            self.restore(self.initial, target)
        self.assert_live(self.base, "Before")
        self.assertEqual((modules / "version").read_text(), "v1")
        self.assertEqual((self.venv / "version").read_text(), "p1")

    def test_hung_install_is_stopped_and_source_restored(self):
        target = self.finish({"lumi.json": '{"install":"sleep 10"}', "index.html": "After"})
        with patch.object(project, "INSTALL_TIMEOUT", 0.05), self.assertRaises(subprocess.TimeoutExpired):
            self.restore(self.initial, target)
        self.assert_live(self.base, "Before")
        self.assertFalse((self.live / ".git/lumi-packages").exists())

    def test_unacknowledged_restore_recovers_previous_packages_on_sync(self):
        packages = self.live / "node_modules"
        packages.mkdir()
        version = packages / "version"
        version.write_text("v1")
        self.restore(self.initial, self.finish({
            "lumi.json": '{"install":"printf v2 > node_modules/version"}', "index.html": "After"
        }))
        self.assertEqual(version.read_text(), "v2")
        project.operation("sync", self.initial)
        self.assert_live(self.base, "Before")
        self.assertEqual(version.read_text(), "v1")
        self.assertFalse((self.live / ".git/lumi-packages").exists())

    def test_failed_build_restores_ignored_assets_and_preserves_data(self):
        self.write({"dist/main.js": "Good", ".next/cache/info": "Cached"})
        script = ("mkdir -p dist build .next/cache && echo Broken > dist/main.js && "
                  "echo Extra > build/rejected && echo Rejected > .next/cache/info && exit 1")
        target = self.finish({"lumi.json": json.dumps({"install": script})})
        with self.assertRaises(project.LaunchError):
            self.restore(self.initial, target)
        self.assertEqual((self.live / "dist/main.js").read_text(), "Good")
        self.assertEqual((self.live / ".next/cache/info").read_text(), "Cached")
        self.assertFalse((self.live / "build").exists())
        self.assertEqual(self.record.read_text(), "One")

    def test_unaccepted_release_restores_builds_after_restart(self):
        command = "for dir in dist build .next; do echo Rejected > $dir/output; done"
        self.write({name + "/output": "Saved" for name in ("dist", "build", ".next")})
        next_version = self.finish({"lumi.json": json.dumps({"install": command})})
        with project.dependencies(self.base, next_version["commit"], publishing=True):
            self.assertEqual((self.live / "dist/output").read_text(), "Rejected\n")
        # The host could not commit this release. The guest sees the previous
        # accepted commit on wake, after the app has already written a record.
        self.record.write_text("New")
        project.settle_packages(self.base)
        for name in ("dist", "build", ".next"):
            self.assertEqual((self.live / name / "output").read_text(), "Saved")
        self.assertEqual(self.record.read_text(), "New")

    def test_interrupted_backup_cleanup_does_not_replay_a_settled_install(self):
        self.write({"dist/asset": "Original"})
        target = self.finish({"lumi.json": '{"install":"echo New > dist/asset"}'})
        restored = self.restore(self.initial, target)
        with patch.object(shutil, "rmtree", side_effect=InterruptedError), self.assertRaises(InterruptedError):
            project.settle_packages(restored["commit"])
        self.assertFalse((self.live / ".git/lumi-packages").exists())
        self.assertTrue((self.live / ".git/lumi-packages-retired").is_dir())
        project.operation("sync", restored)
        self.assertFalse((self.live / ".git/lumi-packages-retired").exists())
        self.assertEqual((self.live / "dist/asset").read_text(), "New\n")

    def test_direct_edits_keep_installs_on_disk_and_never_rerun_setup(self):
        version = self.venv / "version"
        version.write_text("v2")
        command = f"printf v3 >> {version}"
        self.write({"node_modules/local/version": "v2"})
        state = self.finish({"lumi.json": json.dumps({"install": command})})
        next_edit = project.operation("begin", state)
        self.assertEqual(next_edit["base"], state["commit"])
        self.assertEqual(version.read_text(), "v2")
        self.assertEqual((self.live / "node_modules/local/version").read_text(), "v2")
        self.assertNotIn("node_modules/local/version", project.tracked())

    @unittest.skipUnless(shutil.which("npm"), "npm required for the local package check")
    def test_restore_local_dependency_without_network(self):
        target = self.finish({
            "index.html": "After",
            "package.json": '{"name":"my-app","dependencies":{"local-demo":"file:vendor"}}',
            "vendor/package.json": '{"name":"local-demo","version":"0.1.0"}',
            "vendor/index.js": "module.exports = 1",
        })
        self.restore(self.initial, target)
        self.assertEqual((self.live / "node_modules/local-demo/index.js").read_text(), "module.exports = 1")
        self.assertEqual(project.git("status", "--porcelain"), "")
