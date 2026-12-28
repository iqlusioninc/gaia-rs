#!/bin/bash
# Two validators of one kind, and a node of the other kind that is no validator and alone
# knows of a validator that signed twice. A block must get the evidence. Then the same
# with the kinds swapped.
#
#   evidence.sh <examples/validator> <Go's validator> <new directory>
set -u
rust=$1 go=$2 dir=$3
mkdir "$dir" || exit 1
trap 'kill "${pids[@]}" 2>/dev/null' EXIT
check() { # name, port, the validators' program, the other's
    local d=$dir/$1 port=$2
    mkdir "$d" "$d/more"
    mapfile -t ids < <("$rust" -home "$d" -init 2)
    "$rust" -home "$d/more" -init 1 > /dev/null
    mv "$d/more/0" "$d/2"
    cp "$d/0/genesis.json" "$d/2/"
    # The Go program makes a new key if there is none.
    rm "$d"/2/priv_validator_*
    "$3" -home "$d/0" -listen "tcp://127.0.0.1:$port" > "$d/0.out" 2> "$d/0.err" & pids+=($!)
    sleep 1
    "$3" -home "$d/1" -listen "tcp://127.0.0.1:$((port + 1))" -peers "${ids[0]}@127.0.0.1:$port" \
        > "$d/1.out" 2> "$d/1.err" & pids+=($!)
    "$4" -home "$d/2" -listen "tcp://127.0.0.1:$((port + 2))" -peers "${ids[0]}@127.0.0.1:$port" \
        -accuse "$d/1/priv_validator_key.json" > "$d/2.out" 2> "$d/2.err" & pids+=($!)
    for _ in $(seq 30); do
        kill -0 "${pids[@]}" 2>/dev/null || break
        # Also the next block must be the same, as its hash depends on the evidence.
        height=$(grep -a -m1 ^evidence "$d/0.out" | cut -d' ' -f2)
        if [ -n "$height" ] && grep -aqh "^executed $((height + 1)) " "$d/2.out"; then
            [ "$(grep -ah "^executed $height " "$d"/?.out | sort -u | wc -l)" = 1 ] || break
            echo "$1: $(grep -a ^accused "$d/2.out"), and $(grep -a -m1 ^evidence "$d/0.out")"
            return
        fi
        sleep 1
    done
    echo "$1: failed"
    failed=1
}
pids=() failed=0
check "from Go to Rust" 29660 "$rust" "$go"
check "from Rust to Go" 29670 "$go" "$rust"
exit $failed
