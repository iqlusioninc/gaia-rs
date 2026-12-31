#!/bin/bash
# Runs 4 validators, of which 2 are CometBFT nodes, on loopback. Kills and restarts one
# of each kind. All send transactions. Then this compares the app hashes that all got, and
# looks for transactions that are missing, too late, or in two blocks.
#
#   mixed.sh <examples/validator> <Go's validator> <new directory> [seconds per phase]
set -u
rust=$1 go=$2 dir=$3 seconds=${4:-10}
mkdir "$dir" || exit 1
mapfile -t ids < <("$rust" -home "$dir" -init 4)
[ "${#ids[@]}" -eq 4 ] || exit 1
port() { echo $((29650 + $1)); }
declare -A pids
stop() {
    local pid
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || :; done
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || :; done
}
trap stop EXIT
start() { # node, further arguments
    local i=$1 peers= program=$rust
    shift
    [ "$i" -ge 2 ] && program=$go
    for j in 0 1 2 3; do
        [ "$j" = "$i" ] || peers+=${peers:+,}${ids[j]}@127.0.0.1:$(port $j)
    done
    "$program" -home "$dir/$i" -listen "tcp://127.0.0.1:$(port "$i")" -peers "$peers" -user "$i" "$@" \
        >> "$dir/$i.out" 2>> "$dir/$i.err" &
    pids[$i]=$!
}
crash() {
    kill -9 "${pids[$1]}"
    wait "${pids[$1]}" 2>/dev/null
    unset "pids[$1]"
}
heights() {
    for i in 0 1 2 3; do echo -n "$(grep -a ^executed "$dir/$i.out" | tail -1 | cut -d' ' -f2) "; done
    echo "$1"
}
start 0 -faulty
start 1
start 2 -faulty
start 3
sleep "$seconds"; heights "all"
crash 1; sleep "$seconds"; heights "without 1, in Rust"
start 1; sleep "$seconds"; heights "1 is back"
crash 3; sleep "$seconds"; heights "without 3, in Go"
start 3; sleep "$seconds"; heights "3 is back"
crash 0; crash 1; sleep 3; heights "without both in Rust, so none can agree"
start 0; start 1; sleep "$seconds"; heights "they are back"
# Stop writers before reading the Rust block stores and the final logs.
stop
trap - EXIT
"$rust" -check-mixed "$dir" || exit 1
# A node may have executed a block again after a crash.
grep -ah ^executed "$dir"/?.out | sort -u | cut -d' ' -f2 | uniq -d > "$dir/differ"
[ -s "$dir/differ" ] && { echo "app hashes differ:"; head -3 "$dir/differ"; exit 1; }
for i in 0 1 2 3; do grep -a ^executed "$dir/$i.out" | sort -u | wc -l; done
grep -ah ^tx "$dir"/?.out | sort -u > "$dir/txs"
cut -d' ' -f3- "$dir/txs" | sort > "$dir/in-blocks"
[ -s "$dir/in-blocks" ] || { echo "no transactions reached a block"; exit 1; }
uniq -d "$dir/in-blocks" > "$dir/twice"
# Nodes check transactions for the first block, which is 3, at height 0.
awk '$2 > $4 && $2 > 3' "$dir/txs" > "$dir/late"
for bad in twice late; do
    [ -s "$dir/$bad" ] && { echo "transactions are $bad:"; head -3 "$dir/$bad"; exit 1; }
done
# Those of the last moment, and those that a node had when it was killed.
grep -ah ^sent "$dir"/?.out | cut -d' ' -f2- | sort | comm -23 - "$dir/in-blocks" > "$dir/missing"
echo "$(wc -l < "$dir/in-blocks") transactions in blocks, $(wc -l < "$dir/missing") are not"
