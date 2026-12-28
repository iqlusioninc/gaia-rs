"""Compares the blocks and their results at the nodes of network.sh."""
import json
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor

first, *nodes = sys.argv[1:]
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def get(node, path):
    with client.open(f"http://{node}/{path}", timeout=20) as answer:
        return json.load(answer)["result"]


def differs(height):
    paths = [f"block?height={height}", f"block_results?height={height}"]
    answers = [[get(node, path) for path in paths] for node in nodes]
    block = answers[0][0]["block"]
    return (
        any(answer != answers[0] for answer in answers),
        len(block["data"]["txs"]),
        block["header"]["proposer_address"],
    )


last = min(int(get(n, "status")["sync_info"]["latest_block_height"]) for n in nodes)
heights = range(int(first), last + 1)
with ThreadPoolExecutor(8) as threads:
    results = list(threads.map(differs, heights))
wrong = [height for height, result in zip(heights, results) if result[0]]
print(
    f"{first} to {last}: {len(heights)} blocks of {len({r[2] for r in results})} "
    f"validators with {sum(r[1] for r in results)} transactions, different: {wrong}"
)
sys.exit(bool(wrong) or not heights)
