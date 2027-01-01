"""Publish and reopen real Git repositories in two disposable workspaces."""
from contextlib import ExitStack, redirect_stdout
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
import os
from pathlib import Path
import subprocess
import threading
from unittest.mock import patch

import project
import publication
import serve
import supervision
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
        self.ready = self.enterContext(patch.object(serve, "ready", return_value=True))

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

    def test_private_build_and_packaging_events(self):
        old = self.data / "lumi-build.log"
        old.write_text("earlier log")
        saved = self.finish({"lumi.json": json.dumps({
            "build": "head -c 70000 /dev/zero; echo; echo 'build output' >&2; exit 37",
            "artifacts": ["dist/run"],
        })})
        with redirect_stdout(io.StringIO()) as stream, self.assertRaises(ValueError):
            project.operation("export", {**saved, "deployment": True})
        running, failed = map(json.loads, stream.getvalue().splitlines())
        self.assertEqual(running, {"stage": "build", "status": "running"})
        output = failed.pop("output")
        self.assertEqual(failed, {"stage": "build", "status": "failed",
                                  "reason": "build_failed", "exitCode": 37})
        self.assertIn("build output", output)
        self.assertTrue(output.startswith("[truncated]\n"))
        self.assertNotIn("earlier log", output)
        self.assertLessEqual(len(output.encode()), 64 * 1024)

        saved = self.finish({"lumi.json": '{"build":"true","artifacts":["dist/run"]}'})
        with redirect_stdout(io.StringIO()) as stream, self.assertRaises(FileNotFoundError):
            project.operation("export", {**saved, "deployment": True})
        failed = json.loads(stream.getvalue().splitlines()[-1])
        self.assertEqual(failed["stage"], "package")
        self.assertEqual(failed["reason"], "missing_artifact")
        self.assertIn("dist/run", failed["output"])
        self.assertNotIn("build output", failed["output"])

    def test_clipping_does_not_strip_the_prefix_identifying_a_secret(self):
        path = self.data / "lumi-build.log"
        for secret in [
            "password=" + "a" * 70000,
            "-----BEGIN RSA PRIVATE KEY-----\n" + "secret material\n" * 5000 +
            "-----END RSA PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----\n" + ("a" * 64 + "\n") * 1200,
        ]:
            path.write_text(secret.rstrip() + "\nuseful message\n")
            self.assertEqual(publication._tail(path, (None, 0)), "[truncated]\nuseful message\n")
        # A stage boundary can also split a single secret-bearing log line.
        path.write_text("authorization: ")
        position = publication._position(path)
        with path.open("a") as stream:
            stream.write("secret\nmore output\n")
        self.assertEqual(publication._tail(path, position), "[truncated]\nmore output\n")

    def test_failed_first_install_reports_only_the_candidate_output(self):
        saved = self.finish({"lumi.json": '{"install":"echo broken >&2; exit 12"}'})
        export = project.operation("export", saved)
        (self.records / "lumi-server.log").write_text("private earlier run\n")
        with redirect_stdout(io.StringIO()) as stream, self.assertRaises(project.LaunchError):
            self.install({**export, "deployment": True})
        running, failed = map(json.loads, stream.getvalue().splitlines())
        self.assertEqual(running, {"stage": "install", "status": "running"})
        self.assertEqual(failed["reason"], "install_failed")
        self.assertEqual(failed["exitCode"], 12)
        self.assertIn("broken", failed["output"])
        self.assertNotIn("earlier", failed["output"])

    def test_failed_start_and_service_checks_preserve_diagnostics_before_recovery(self):
        first = self.install(project.operation("export", self.initial))
        second = project.operation("export", self.finish({"index.html": "Broken"}))
        previous = first["commit"]

        def fail(action):
            if action == "publish":
                (self.records / "lumi-server.log").write_text("could not start app\n")
                raise project.LaunchError("Could not start.", 23)

        self.refresh.side_effect = fail
        with redirect_stdout(io.StringIO()) as stream, self.assertRaises(project.LaunchError):
            self.install({**second, "deployment": True}, previous)
        failed = json.loads(stream.getvalue().splitlines()[-1])
        self.assertEqual(failed["reason"], "start_failed")
        self.assertEqual(failed["exitCode"], 23)
        self.assertIn("could not start app", failed["output"])

        self.refresh.side_effect = None
        failure = supervision.FailedJob({"name": "broker", "reason": "exit", "exitCode": 5})
        with patch.object(supervision, "wait_services", side_effect=failure), \
                redirect_stdout(io.StringIO()) as stream, self.assertRaises(supervision.FailedJob):
            self.install({**second, "deployment": True}, previous)
        failed = json.loads(stream.getvalue().splitlines()[-1])
        self.assertEqual(failed["stage"], "services")
        self.assertEqual(failed["reason"], "job_failed")
        self.assertEqual(failed["exitCode"], 5)
        self.assertEqual(self.published_git("rev-parse", "HEAD"), previous)
        self.refresh.assert_called_with("stop")
        with patch.object(supervision, "wait_services", side_effect=failure), \
                self.assertRaises(supervision.FailedJob):
            self.release({**first, "recover": True})
        self.assertEqual(self.release({**first, "recover": True}), first)
        self.refresh.assert_called_with("publish")
        self.ready.return_value = False
        with self.assertRaisesRegex(project.LaunchError, "web server stopped"):
            self.release({**first, "recover": True})

    def test_testing_current_edits_does_not_take_pis_lock_or_change_git_state(self):
        self.write({"index.html": "Staged"})
        project.git("add", "index.html")
        self.write({
            "index.html": "Working", "new": "Unsaved",
            ".env": "private", "app.db": "private", "out/old": "obsolete",
            "lumi.json": '{"build":"mkdir out; cp new out/new","artifacts":["out/"]}',
        })
        exclude = self.live / ".git/info/exclude"
        original = exclude.read_bytes()
        refs = project.git("show-ref")
        with project.workspace(), patch("fcntl.flock", side_effect=AssertionError("nested lock")), \
                redirect_stdout(io.StringIO()) as stream:
            export = project.operation("export", {"test": True, "deployment": True})
        self.assertEqual(export["services"], {})
        self.assertEqual(original, exclude.read_bytes())
        self.assertEqual(project.git("show-ref"), refs)
        self.assertEqual(project.git("show", ":index.html"), "Staged")
        self.assert_live(self.base, "Working")
        with patch.object(publication, "_check_http") as probe, redirect_stdout(stream):
            self.install({**export, "test": True, "deployment": True})
        probe.assert_called_once()
        events = [json.loads(line) for line in stream.getvalue().splitlines()]
        self.assertEqual([(e["stage"], e["status"]) for e in events],
                         [(stage, status) for stage in ("build", "package", "install", "start", "services", "http")
                          for status in ("running", "succeeded")])
        self.assertEqual((self.published / "index.html").read_text(), "Working")
        self.assertEqual((self.published / "out/new").read_text(), "Unsaved")
        for path in (".env", "app.db", "out/old"):
            self.assertFalse((self.published / path).exists())
        self.assertFalse((self.records / "tasks").exists())

    def test_rollback_uses_the_selected_artifacts_without_building_again(self):
        state = self.finish({"lumi.json": '{"artifacts":["dist/"]}', "dist/version": "One"})
        first = self.install(project.operation("export", state))
        self.write({"dist/version": "Two"})
        second = self.install(project.operation("export", state), first["commit"])
        record = self.records / "shared"
        record.write_text("Production")
        version = self.published / "dist/version"
        rollback = {**first, "previous": second["commit"], "rollback": True, "deployment": True}
        with patch.object(publication, "_bundle", side_effect=AssertionError("unexpected transfer")), \
                patch("artifacts.run", side_effect=AssertionError("unexpected rebuild")), \
                redirect_stdout(io.StringIO()) as stream:
            self.refresh.side_effect = project.LaunchError()
            with self.assertRaises(project.LaunchError):
                self.release(rollback)
            self.assertEqual(self.published_git("rev-parse", "HEAD"), second["commit"])
            self.assertEqual(version.read_text(), "Two")
            self.refresh.side_effect = None
            self.assertEqual(self.release(rollback), first)
        self.assertNotIn('"stage": "build"', stream.getvalue())
        self.assertEqual(version.read_text(), "One")
        self.assertEqual(record.read_text(), "Production")
        self.assertEqual(self.published_git("rev-parse", "HEAD"), first["commit"])
        self.assertEqual(self.release({**second, "recover": True}), second)
        self.assertEqual(version.read_text(), "Two")

    def test_disposable_http_probe_does_not_follow_redirects_or_copy_response_data(self):
        requested = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                requested.append(self.path)
                self.send_response(self.server.status)
                self.send_header("Location", "/other")
                self.end_headers()
                self.wfile.write(b"private details")

        with HTTPServer(("127.0.0.1", 0), Handler) as server, \
                patch.object(serve, "PORT", server.server_port):
            worker = threading.Thread(target=server.serve_forever, args=(0.01,))
            worker.start()
            try:
                for server.status in (200, 302, 401):
                    publication._check_http()
                server.status = 503
                with self.assertRaisesRegex(RuntimeError, "^GET / returned HTTP 503$"):
                    publication._check_http()
            finally:
                server.shutdown()
                worker.join()
            self.assertEqual(requested, ["/"] * 4)
