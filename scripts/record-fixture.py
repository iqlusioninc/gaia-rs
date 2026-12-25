#!/usr/bin/env python3
"""Records the RPC answers that crates/gaia-verify/tests/recorded.rs replays.

usage: record-fixture.py <rpc-url> <height> <output.json>

Records the trusted header at <height>, the two blocks after it, and one proof
per store of the state after <height>. Answers are stored as served.
"""
import json
import re
import sys
import urllib.request

ROOT = __file__.rsplit("/", 2)[0]


def main() -> None:
    url, height, output = sys.argv[1], int(sys.argv[2]), sys.argv[3]
    source = open(f"{ROOT}/crates/gaia-verify/src/state.rs").read()
    stores = re.findall(r'^    "([^"]+)",$', source, re.M)
    paths = []
    for h in range(height, height + 3):
        paths.append(f"/commit?height={h}")
        paths += [f"/validators?height={h}&page={p}&per_page=100" for p in (1, 2)]
        paths += [f"/block?height={h}", f"/block_results?height={h}"]
        paths.append(f"/consensus_params?height={h}")
    query = "/abci_query?path=%22/store/{}/key%22&data=0x{}&height={}&prove=true"
    paths += [query.format(s, "00", height) for s in stores]
    # The bond denom's supply (present) and a key that does not exist.
    paths += [query.format("bank", k, height) for k in ("007561746f6d", "ffee")]
    recorded = {}
    for path in paths:
        request = urllib.request.Request(url + path, headers={"User-Agent": "gaia-rs"})
        with urllib.request.urlopen(request, timeout=20) as response:
            result = json.load(response)["result"]
        if path.startswith("/block_results"):
            # Only the hashed parts; events are large and unused.
            for tx in result["txs_results"] or []:
                tx.pop("events", None)
            result.pop("finalize_block_events", None)
        recorded[path] = result
    with open(output, "w") as f:
        json.dump({"height": height, "results": recorded}, f, separators=(",", ":"), sort_keys=True)
        f.write("\n")


main()
