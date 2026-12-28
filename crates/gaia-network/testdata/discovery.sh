#!/bin/bash
# Runs 4 validators, of which 2 are CometBFT nodes, on loopback. They only know the first
# one, and have to find each other. Then that one is killed. Later, two more nodes, one of
# each kind, get the keys of the validators 1 and 3, which so sign twice. Blocks must get
# evidence against both, and all nodes the same app hashes, which depend on it.
#
#   discovery.sh <examples/validator> <Go's validator> <new directory>
set -u
rust=$1 go=$2 dir=$3
mkdir "$dir" "$dir/more" || exit 1
mapfile -t ids < <("$rust" -home "$dir" -init 4)
mapfile -t more < <("$rust" -home "$dir/more" -init 2)
ids+=("${more[@]}")
# Nodes 4 and 5 are the validators 1 and 3 again.
for i in 0 1; do
    mv "$dir/more/$i" "$dir/$((4 + i))"
    cp "$dir/$((1 + 2 * i))"/{genesis,priv_validator_key,priv_validator_state}.json "$dir/$((4 + i))"
done
declare -A pids
trap 'kill "${pids[@]}" 2>/dev/null' EXIT
address() { echo "${ids[$1]}@127.0.0.1:$((29650 + $1))"; }
start() { # node, seeds, further arguments
    local i=$1 seeds=$2 program=$rust
    shift 2
    case $i in 2 | 3 | 5) program=$go ;; esac
    "$program" -home "$dir/$i" -listen "tcp://127.0.0.1:$((29650 + i))" -seeds "$seeds" "$@" \
        >> "$dir/$i.out" 2>> "$dir/$i.err" &
    pids[$i]=$!
}
last() { grep -a "^$2" "$dir/$1.out" | tail -1 | cut -d' ' -f2; }
fail() { echo "$1"; exit 1; }
# Seconds, and a condition for `eval`.
wait_until() {
    for _ in $(seq "$1"); do eval "$2" && return; sleep 1; done
    for i in "${!pids[@]}"; do echo "node $i: $(last "$i" peers) peers, block $(last "$i" executed)"; done
    fail "not after $1 seconds: $2"
}
all_have() { for i in $1; do [ "$(last "$i" peers)" = "$2" ] || return 1; done; }
at_least() { for i in $1; do [ "$(last "$i" executed)" -ge "$2" ] 2>/dev/null || return 1; done; }
start 0 none
sleep 1
for i in 1 2 3; do start $i "$(address 0)"; done
wait_until 90 'all_have "0 1 2 3" 3'
echo "all found each other after $SECONDS seconds"
kill -9 "${pids[0]}"
wait "${pids[0]}" 2>/dev/null
unset "pids[0]"
height=$(last 1 executed)
wait_until 30 'at_least "1 2 3" $((height + 5))'
echo "they go on without the first one"
start 0 "$(address 1)"
wait_until 30 'at_least "0 1 2 3" $((height + 10))'
start 4 "$(address 0)" -faulty
start 5 "$(address 0)" -faulty
signed_twice() { grep -ah ^evidence "$dir"/2.out | cut -d' ' -f3 | sort -u | wc -l; }
wait_until 90 '[ "$(signed_twice)" = 2 ]'
height=$(last 2 executed)
wait_until 30 'at_least "0 1 2 3" $((height + 3))'
echo "blocks have evidence against two validators, $(grep -ac ^evidence "$dir/2.out") times"
grep -ah ^executed "$dir"/?.out | sort -u | cut -d' ' -f2 | uniq -d > "$dir/differ"
[ -s "$dir/differ" ] && fail "app hashes differ: $(head -3 "$dir/differ")"
for i in 0 1 2 3; do echo "node $i: $(grep -a ^executed "$dir/$i.out" | sort -u | wc -l) blocks"; done
