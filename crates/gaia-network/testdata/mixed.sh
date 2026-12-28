#!/bin/bash
# Runs 4 validators, of which 2 are CometBFT nodes, on loopback. Kills and restarts one
# of each kind, and then compares the app hashes that all got.
#
#   mixed.sh <examples/validator> <Go's validator> <new directory> [seconds per phase]
set -u
rust=$1 go=$2 dir=$3 seconds=${4:-10}
mkdir "$dir" || exit 1
mapfile -t ids < <("$rust" -home "$dir" -init 4)
port() { echo $((29650 + $1)); }
declare -A pids
trap 'kill "${pids[@]}" 2>/dev/null' EXIT
start() { # node, further arguments
    local i=$1 peers= program=$rust
    shift
    [ "$i" -ge 2 ] && program=$go
    for j in 0 1 2 3; do
        [ "$j" = "$i" ] || peers+=${peers:+,}${ids[j]}@127.0.0.1:$(port $j)
    done
    "$program" -home "$dir/$i" -listen "tcp://127.0.0.1:$(port "$i")" -peers "$peers" "$@" \
        >> "$dir/$i.out" 2>> "$dir/$i.err" &
    pids[$i]=$!
}
crash() {
    kill -9 "${pids[$1]}"
    wait "${pids[$1]}" 2>/dev/null
    unset "pids[$1]"
}
heights() {
    for i in 0 1 2 3; do echo -n "$(tail -1 "$dir/$i.out" | cut -d' ' -f2) "; done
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
# A node may have executed a block again after a crash.
sort -u "$dir"/?.out | cut -d' ' -f2 | uniq -d > "$dir/differ"
[ -s "$dir/differ" ] && { echo "app hashes differ:"; head -3 "$dir/differ"; exit 1; }
for i in 0 1 2 3; do sort -u "$dir/$i.out" | wc -l; done
