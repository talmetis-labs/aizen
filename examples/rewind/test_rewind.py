"""Offline regression tests. Requires the public commit history, no model calls."""

from pathlib import Path
import unittest, sys
from rewind import tree, prompt, CASES, retrieve, sha, REV
from score import inspect
import json

ROOT = Path(__file__).resolve().parent
REPO = Path(sys.argv.pop()) if len(sys.argv) > 1 else ROOT.parents[1]


class RewindTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.files = tree(REPO)

    def test_scope(self):
        self.assertEqual(len(self.files), 431)
        self.assertTrue(
            all(p.startswith("src/") and p.endswith(".rs") for p in self.files)
        )
        content = prompt(self.files.items())
        for commit, _ in json.loads((ROOT / "targets.json").read_text()):
            self.assertNotIn(commit, content)
        self.assertEqual(
            sha(content.encode()),
            "c16c883f0458908830100a80658cd8fa6f8398732488c13418898cd3686eed9f",
        )

    def test_retrieval(self):
        subset = retrieve(self.files)
        self.assertLessEqual(sum(len(s) for _, s in subset), 24000 * len(CASES))
        self.assertTrue(all(s in self.files[p] for p, s in subset))

    def test_replay(self):
        report = json.loads(
            (ROOT / "report.js")
            .read_text()[len("window.REWIND = ") :]
            .strip()
            .rstrip(";")
        )
        for mode in ["short", "full"]:
            recorded = inspect(REPO, self.files, ROOT / "evidence", mode)
            self.assertEqual(recorded, report[mode])
            self.assertEqual(recorded["rev"], REV)
            self.assertGreater(recorded["usage"]["prompt_tokens"], 0)
        self.assertGreater(
            report["full"]["usage"]["prompt_tokens"],
            report["short"]["usage"]["prompt_tokens"],
        )


if __name__ == "__main__":
    unittest.main()
