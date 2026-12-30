import contextlib
import importlib.util
import io
from pathlib import Path
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[2] / "docker" / "resolve-tools.py"
SPEC = importlib.util.spec_from_file_location("resolve_tools", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
resolve_tools = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(resolve_tools)

VALID_LABELS = {
    "org.flori.yt_dlp_version": "2026.12.12",
    "org.flori.codex_version": "0.180.0",
    "org.flori.codex_sha256": "a" * 64,
    "org.flori.claude_version": "2.1.358",
    "org.flori.claude_sha256": "b" * 64,
    "org.flori.agy_version": "1.6.6",
    "org.flori.agy_url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.6/linux_amd64/antigravity.tar.gz",
    "org.flori.agy_sha512": "c" * 128,
}


class ResolveToolsTest(unittest.TestCase):
    def test_cached_uses_local_labels_without_network(self) -> None:
        stdout = io.StringIO()
        stderr = io.StringIO()
        with (
            mock.patch.object(resolve_tools, "cached_labels", return_value=VALID_LABELS),
            mock.patch.object(resolve_tools, "resolve_ytdlp", side_effect=AssertionError("network called")),
            mock.patch.object(resolve_tools, "resolve_codex", side_effect=AssertionError("network called")),
            mock.patch.object(resolve_tools, "resolve_claude", side_effect=AssertionError("network called")),
            mock.patch.object(resolve_tools, "resolve_agy", side_effect=AssertionError("network called")),
            contextlib.redirect_stdout(stdout),
            contextlib.redirect_stderr(stderr),
        ):
            code = resolve_tools.main(["--cached"])

        self.assertEqual(code, 0)
        lines = stdout.getvalue().strip().splitlines()
        self.assertEqual(len(lines), len(resolve_tools.ORDER))
        self.assertEqual(lines[0], "YT_DLP_VERSION=2026.12.12")
        self.assertEqual(lines[-1], f"AGY_SHA512={'c' * 128}")
        self.assertIn("tools (cached):", stderr.getvalue())

    def test_cached_falls_back_to_live_when_labels_missing(self) -> None:
        stdout = io.StringIO()
        stderr = io.StringIO()
        with (
            mock.patch.object(resolve_tools, "cached_labels", return_value={}),
            mock.patch.object(resolve_tools, "resolve_ytdlp", return_value={"YT_DLP_VERSION": "2026.12.12"}) as m_yt,
            mock.patch.object(
                resolve_tools,
                "resolve_codex",
                return_value={"CODEX_VERSION": "0.180.0", "CODEX_SHA256": "a" * 64},
            ) as m_codex,
            mock.patch.object(
                resolve_tools,
                "resolve_claude",
                return_value={"CLAUDE_VERSION": "2.1.358", "CLAUDE_SHA256": "b" * 64},
            ) as m_claude,
            mock.patch.object(
                resolve_tools,
                "resolve_agy",
                return_value={
                    "AGY_VERSION": "1.6.6",
                    "AGY_URL": VALID_LABELS["org.flori.agy_url"],
                    "AGY_SHA512": "c" * 128,
                },
            ) as m_agy,
            contextlib.redirect_stdout(stdout),
            contextlib.redirect_stderr(stderr),
        ):
            code = resolve_tools.main(["--cached"])

        self.assertEqual(code, 0)
        self.assertEqual(m_yt.call_count, 1)
        self.assertEqual(m_codex.call_count, 1)
        self.assertEqual(m_claude.call_count, 1)
        self.assertEqual(m_agy.call_count, 1)
        self.assertEqual(len(stdout.getvalue().strip().splitlines()), len(resolve_tools.ORDER))

    def test_unknown_argument_returns_2(self) -> None:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = resolve_tools.main(["--bogus"])
        self.assertEqual(code, 2)
        self.assertIn("--bogus", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
