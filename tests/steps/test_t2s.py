"""t2s.py against a fake opencc module."""

import contextlib
import io
import json
import pathlib
import sys
import tempfile
import types
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "steps"))

import t2s  # noqa: E402


class T2sTest(unittest.TestCase):
    def setUp(self) -> None:
        self.configs: list[str] = []
        table = str.maketrans("隻動變從無為勝標題", "只动变从无为胜标题")
        configs = self.configs

        class OpenCC:
            def __init__(self, config: str) -> None:
                configs.append(config)

            def convert(self, text: str) -> str:
                return text.translate(table)

        module = types.ModuleType("opencc")
        module.OpenCC = OpenCC
        patch = mock.patch.dict(sys.modules, {"opencc": module})
        patch.start()
        self.addCleanup(patch.stop)

    def test_t2s_converts_every_string(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            source, out = pathlib.Path(tmp, "in.json"), pathlib.Path(tmp, "out.json")
            source.write_text(
                json.dumps(["一隻股票", "1\n00:00:00,000 --> 00:00:01,000\n變得從無到有\n", "Hello"]),
                encoding="utf-8",
            )
            self.assertEqual(t2s.main(["t2s.py", str(source), str(out)]), 0)
            self.assertEqual(
                json.loads(out.read_text(encoding="utf-8")),
                ["一只股票", "1\n00:00:00,000 --> 00:00:01,000\n变得从无到有\n", "Hello"],
            )
            self.assertEqual(self.configs, ["t2s"])

    def test_rejects_non_array_input_with_permanent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            source, out = pathlib.Path(tmp, "in.json"), pathlib.Path(tmp, "out.json")
            source.write_text(json.dumps({"title": "標題"}), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(t2s.main(["t2s.py", str(source), str(out)]), t2s.PERMANENT)

    def test_bad_arguments_exit_permanent(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(t2s.main(["t2s.py", "only-one"]), t2s.PERMANENT)


if __name__ == "__main__":
    unittest.main()
