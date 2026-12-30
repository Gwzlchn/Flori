#!/usr/bin/env python3
"""Resolve latest versions and checksums for Flori's Docker tools image.

Prints KEY=VALUE build args to stdout for `docker build`. If an upstream
endpoint fails, falls back to the matching `org.flori.*` label on the local
`flori-tools:local` image with a warning on stderr.
"""

from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import subprocess
import sys
import urllib.request

IMAGE_TAG = os.environ.get("FLORI_TOOLS_IMAGE", "flori-tools:local")
TIMEOUT_S = 15
UA = "flori-build/1.0"

VERSION_RE = re.compile(r"^[0-9A-Za-z._-]+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
SHA512_RE = re.compile(r"^[0-9a-f]{128}$")
AGY_URL_RE = re.compile(
    r"^https://storage\.googleapis\.com/antigravity-public/antigravity-cli/"
    r"[0-9A-Za-z._/-]+\.tar\.gz$"
)


def fetch_text(url: str) -> str:
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=TIMEOUT_S) as resp:
        return resp.read().decode("utf-8")


def fetch_json(url: str) -> dict:
    return json.loads(fetch_text(url))


def resolve_ytdlp() -> dict[str, str]:
    data = fetch_json("https://pypi.org/pypi/yt-dlp/json")
    return {"YT_DLP_VERSION": str(data["info"]["version"]).strip()}


def resolve_codex() -> dict[str, str]:
    data = fetch_json("https://api.github.com/repos/openai/codex/releases/latest")
    tag = str(data["tag_name"]).strip()
    version = tag.removeprefix("rust-v").removeprefix("v")
    name = "codex-x86_64-unknown-linux-musl.tar.gz"
    asset = next((a for a in data.get("assets", []) if a.get("name") == name), None)
    if not asset or not asset.get("digest"):
        raise ValueError(f"missing {name} digest in release {tag}")
    digest = str(asset["digest"]).strip().removeprefix("sha256:")
    return {"CODEX_VERSION": version, "CODEX_SHA256": digest}


def resolve_claude() -> dict[str, str]:
    version = fetch_text("https://downloads.claude.ai/claude-code-releases/latest").strip()
    manifest = fetch_json(
        f"https://downloads.claude.ai/claude-code-releases/{version}/manifest.json"
    )
    checksum = str(manifest["platforms"]["linux-x64"]["checksum"]).strip()
    return {"CLAUDE_VERSION": version, "CLAUDE_SHA256": checksum}


def resolve_agy() -> dict[str, str]:
    data = fetch_json(
        "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/"
        "manifests/linux_amd64.json"
    )
    return {
        "AGY_VERSION": str(data["version"]).strip(),
        "AGY_URL": str(data["url"]).strip(),
        "AGY_SHA512": str(data["sha512"]).strip(),
    }


def cached_labels() -> dict[str, str]:
    seen: list[str] = []
    for tag in (IMAGE_TAG, "flori:local"):
        if tag in seen:
            continue
        seen.append(tag)
        try:
            out = subprocess.check_output(
                ["docker", "image", "inspect", tag, "--format", "{{json .Config.Labels}}"],
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip()
            labels = json.loads(out) if out and out != "null" else {}
            if labels:
                return labels
        except (OSError, subprocess.CalledProcessError, json.JSONDecodeError):
            continue
    return {}


def validate(values: dict[str, str]) -> None:
    for key in ("YT_DLP_VERSION", "CODEX_VERSION", "CLAUDE_VERSION", "AGY_VERSION"):
        val = values.get(key, "")
        if not VERSION_RE.match(val):
            raise ValueError(f"invalid {key}: {val!r}")
    for key in ("CODEX_SHA256", "CLAUDE_SHA256"):
        val = values.get(key, "")
        if not SHA256_RE.match(val):
            raise ValueError(f"invalid {key}: {val!r}")
    agy_sha = values.get("AGY_SHA512", "")
    if not SHA512_RE.match(agy_sha):
        raise ValueError(f"invalid AGY_SHA512: {agy_sha!r}")
    agy_url = values.get("AGY_URL", "")
    if not AGY_URL_RE.match(agy_url):
        raise ValueError(f"invalid AGY_URL: {agy_url!r}")


ORDER = (
    "YT_DLP_VERSION",
    "CODEX_VERSION",
    "CODEX_SHA256",
    "CLAUDE_VERSION",
    "CLAUDE_SHA256",
    "AGY_VERSION",
    "AGY_URL",
    "AGY_SHA512",
)


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    for arg in args:
        if arg != "--cached":
            print(f"resolve-tools: error: unknown argument {arg!r}", file=sys.stderr)
            return 2
    use_cached = "--cached" in args

    labels: dict[str, str] | None = None
    if use_cached:
        labels = cached_labels()
        cached = {key: labels.get(f"org.flori.{key.lower()}", "") for key in ORDER}
        if all(cached.values()):
            try:
                validate(cached)
            except ValueError:
                pass
            else:
                print(
                    f"tools (cached): yt-dlp={cached['YT_DLP_VERSION']} codex={cached['CODEX_VERSION']} "
                    f"claude={cached['CLAUDE_VERSION']} agy={cached['AGY_VERSION']}",
                    file=sys.stderr,
                )
                for key in ORDER:
                    print(f"{key}={cached[key]}")
                return 0

    resolvers = {
        "yt-dlp": (resolve_ytdlp, ("YT_DLP_VERSION",)),
        "codex": (resolve_codex, ("CODEX_VERSION", "CODEX_SHA256")),
        "claude": (resolve_claude, ("CLAUDE_VERSION", "CLAUDE_SHA256")),
        "agy": (resolve_agy, ("AGY_VERSION", "AGY_URL", "AGY_SHA512")),
    }
    values: dict[str, str] = {}
    with ThreadPoolExecutor(max_workers=len(resolvers)) as pool:
        futures = {name: pool.submit(fn) for name, (fn, _) in resolvers.items()}
        for name, fut in futures.items():
            _, keys = resolvers[name]
            try:
                values.update(fut.result())
            except Exception as err:
                if labels is None:
                    labels = cached_labels()
                fallback = {
                    key: labels.get(f"org.flori.{key.lower()}", "") for key in keys
                }
                if not all(fallback.values()):
                    print(
                        f"resolve-tools: error: {name} upstream check failed ({err}) "
                        f"and no cached label on {IMAGE_TAG}",
                        file=sys.stderr,
                    )
                    return 1
                values.update(fallback)
                ver = fallback[keys[0]]
                print(
                    f"resolve-tools: warning: {name} upstream check failed ({err}), "
                    f"reusing cached {ver}",
                    file=sys.stderr,
                )

    try:
        validate(values)
    except ValueError as err:
        print(f"resolve-tools: error: {err}", file=sys.stderr)
        return 1

    print(
        f"tools: yt-dlp={values['YT_DLP_VERSION']} codex={values['CODEX_VERSION']} "
        f"claude={values['CLAUDE_VERSION']} agy={values['AGY_VERSION']}",
        file=sys.stderr,
    )
    for key in ORDER:
        print(f"{key}={values[key]}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
