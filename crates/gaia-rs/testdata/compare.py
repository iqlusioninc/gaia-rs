"""Compares the blocks and their results at the nodes of network.sh."""
import base64
import hashlib
import json
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor

first, chain, sent, *nodes = sys.argv[1:]
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def get(node, path):
    with client.open(f"http://{node}/{path}", timeout=20) as answer:
        return json.load(answer)["result"]


def differs(height):
    paths = [f"block?height={height}", f"block_results?height={height}"]
    answers = [[get(node, path) for path in paths] for node in nodes]
    block = answers[0][0]["block"]
    return (
        block["header"]["chain_id"] != chain
        or int(block["header"]["height"]) != height
        or any(answer != answers[0] for answer in answers),
        [hashlib.sha256(base64.b64decode(tx, validate=True)).hexdigest().upper()
         for tx in block["data"]["txs"] or []],
        block["header"]["proposer_address"],
    )


last = min(int(get(n, "status")["sync_info"]["latest_block_height"]) for n in nodes)
heights = range(int(first), last + 1)
with ThreadPoolExecutor(8) as threads:
    results = list(threads.map(differs, heights))
wrong = [height for height, result in zip(heights, results) if result[0]]
with open(sent) as log:
    expected = [line.split()[0] for line in log]
included = [tx for _, txs, _ in results for tx in txs]
if not expected or len(set(expected)) != len(expected) or sorted(included) != sorted(expected):
    sys.exit("Expected each submitted transaction in exactly one block")
if len({r[2] for r in results}) != len(nodes):
    sys.exit("Expected all four validators to propose blocks")
print(
    f"{first} to {last}: {len(heights)} blocks of {len({r[2] for r in results})} "
    f"validators with {len(included)} transactions, different: {wrong}"
)
sys.exit(bool(wrong) or not heights)
