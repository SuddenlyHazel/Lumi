from pathlib import Path
import os
import tempfile
import unittest

from observe import tail


class Observe(unittest.TestCase):
    def test_tail_skips_partial_lines_and_non_regular_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "log"
            log.write_text("token=" + "x" * 9000 + "\nlast line\n")
            self.assertEqual(tail(log), "last line\n")
            (root / "link").symlink_to(log)
            os.mkfifo(root / "pipe")
            for name in ("link", "pipe", "missing"):
                self.assertIsNone(tail(root / name))
