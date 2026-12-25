#!/usr/bin/env python3
"""Saves blocks and their results for replay.

usage: record-blocks.py <rpc-url> <first-height> <count> <directory>

Writes <height>.json.gz with the answers to /block, /block_results and
/commit as served. Heights already saved are skipped.
"""
import concurrent.futures
import gzip
import json
import pathlib
import sys
import time
import urllib.request

ATTEMPTS = 6


def get(url: str) -> dict:
    for attempt in range(ATTEMPTS):
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "gaia-rs"})
            with urllib.request.urlopen(request, timeout=30) as response:
                return json.load(response)["result"]
        except (OSError, KeyError, ValueError):
            if attempt == ATTEMPTS - 1:
                raise
            time.sleep(2**attempt)
    raise AssertionError


def main() -> None:
    url, first, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    directory = pathlib.Path(sys.argv[4])
    directory.mkdir(parents=True, exist_ok=True)

    def save(height: int) -> None:
        path = directory / f"{height}.json.gz"
        if path.exists():
            return
        names = ("block", "block_results", "commit")
        answers = {name: get(f"{url}/{name}?height={height}") for name in names}
        partial = path.with_suffix(".partial")
        with gzip.open(partial, "wt") as f:
            json.dump(answers, f, separators=(",", ":"))
        partial.rename(path)

    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        list(pool.map(save, range(first, first + count)))


main()
