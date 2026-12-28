#!/usr/bin/env python3
"""Resolve current upstream releases before building a Rust integration."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import json
import tarfile
import port_upstreams
import http.client
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

PACKAGE_METADATA = (
    ("llm-fingerprint-detector", "https://raw.githubusercontent.com/ToseaAI/llm-fingerprint-detector/HEAD/package.json"),
    ("dsh-connect-workbuddy", "https://registry.npmjs.org/dsh-connect-workbuddy/latest"),
    ("dsh-vision-router", "https://registry.npmjs.org/dsh-vision-router/latest"),
)
GIT_RELEASES = {
    "dsh-our-free-model": "https://github.com/Ebony-Vinyl/dsh-our-free-model.git",
    "context-attachment-manager": "https://github.com/chipfighter/context-attachment-manager.git",
    "modelprint": "https://github.com/unclecode/modelprint.git",
}
TIMEOUT_SECONDS = 20


def port_blockers(ports: dict[str, str], latest_by_name: dict[str, str]) -> list[tuple[str, str, str]]:
    blocked = []
    for name, latest in latest_by_name.items():
        version = ports.get(name)
        if version != latest:
            blocked.append((name, latest, version or "none"))
    return blocked


def fetch_json(url: str) -> object:
    request = urllib.request.Request(
        url, headers={"Accept": "application/json", "User-Agent": "Young-Router/rust-upstream-check"}
    )
    last_error = None
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as response:
                return json.load(response)
        except (http.client.IncompleteRead, OSError, urllib.error.URLError, TimeoutError) as error:
            last_error = error
            if attempt < 2:
                time.sleep(0.5 * (attempt + 1))
    raise OSError(f"download failed after three attempts: {last_error}") from last_error


def latest_stable_release(source: str) -> str:
    for attempt in range(2):
        try:
            result = subprocess.run(
                ["git", "ls-remote", "--tags", "--refs", source],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=TIMEOUT_SECONDS,
                check=True,
            )
            break
        except subprocess.CalledProcessError as error:
            if attempt or error.returncode != 128:
                raise
            time.sleep(0.5)
    candidates: list[tuple[tuple[int, int, int], str]] = []
    for line in result.stdout.splitlines():
        _revision, separator, reference = line.partition("	")
        if not separator or not reference.startswith("refs/tags/"):
            continue
        tag = reference.removeprefix("refs/tags/").strip()
        match = re.fullmatch(r"v?([0-9]+)\.([0-9]+)\.([0-9]+)", tag)
        if match:
            candidates.append((tuple(map(int, match.groups())), tag))
    if not candidates:
        raise ValueError(f"{source} has no stable semantic-version release")
    return max(candidates)[1]


def package_version(name: str, url: str) -> str:
    payload = fetch_json(url)
    if not isinstance(payload, dict):
        raise ValueError(f"{name} metadata is not a JSON object")
    latest = payload.get("version")
    if not isinstance(latest, str) or not latest:
        raise ValueError(f"{name} has no published package version")
    return latest


def resolve_versions() -> dict[str, str]:
    with ThreadPoolExecutor(max_workers=len(PACKAGE_METADATA) + len(GIT_RELEASES)) as pool:
        pending = {name: pool.submit(package_version, name, url) for name, url in PACKAGE_METADATA}
        pending.update((name, pool.submit(latest_stable_release, url)) for name, url in GIT_RELEASES.items())
        return {name: task.result() for name, task in pending.items()}


def main() -> int:
    try:
        resolved = resolve_versions()
    except (OSError, ValueError, subprocess.SubprocessError, json.JSONDecodeError) as error:
        print(f"Could not resolve upstream versions before build: {error}", file=sys.stderr)
        return 1
    for name, version in resolved.items():
        print(f"{name} latest: {version}")
    ports = json.loads((port_upstreams.ROOT / "versions.json").read_text(encoding="utf-8"))
    pending = port_blockers(ports, resolved)
    if "--regenerate" in sys.argv:
        pending += [(name, version, version) for name, version in resolved.items()
                    if name != "dsh-connect-workbuddy" and ports.get(name) == version]
    if pending:
        try:
            port_upstreams.update(ports, pending)
        except (OSError, ValueError, KeyError, SyntaxError, tarfile.TarError, http.client.HTTPException) as error:
            print(f"Cannot update Rust integrations: {error}", file=sys.stderr)
            return 1
        for name, latest, previous in pending:
            print(f"Regenerated Rust data for {name}: {previous} -> {latest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
