#!/bin/bash
# A network of two validators of gaiad v29.2.1 and two of gaia-rs that goes on from the
# Hub's state. Sends transactions to all of them, kills one of each kind, and compares
# all blocks and results.
#
#   network.sh <gaiad> <gaia-rs> <directory> <first height>
#
# The directory must have:
#   nodes   from `forkhub <home of gaiad> nodes 4` (forkhub.go, built in Gaia's module)
#   go      that home, which forkhub changed
#   rust    the same state for gaia-rs, after `cargo run -p gaia-state --example change`
# It gets `run`, with copies of the states. Files that never change are linked.
set -u
umask 077
gaiad=$1 gaia_rs=$2 dir=$3 first=$4
here=$(dirname "$(realpath "$0")")
forkhub=${FORKHUB:-forkhub}
# Keep signatures scoped to the disposable chain in this fixture.
chain=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["chain_id"])' "$dir/nodes/genesis.json") || exit 1
[[ "$chain" =~ ^gaia-rs-[a-zA-Z0-9_.-]+$ ]] || { echo "expected a gaia-rs test chain"; exit 1; }
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
[ ! -e "$dir/run" ] || { echo "$dir/run exists"; exit 1; }

p2p() { echo 127.0.0.1:$((29680 + $1)); }
rpc() { echo 127.0.0.1:$((29690 + $1)); }
fail() { echo "FAILED: $*"; exit 1; }

copy() {
  mkdir -p "$2"
  (cd "$1" && find . -type d -exec mkdir -p "$2/{}" \; &&
    find . \( -name '*.sst' -o -name '*.ldb' \) -exec cp -l {} "$2/{}" \; &&
    find . -type f ! -name '*.sst' ! -name '*.ldb' ! -name 'LOCK' ! -name '*.lock' \
      -exec cp {} "$2/{}" \;)
}
dir=$(realpath "$dir")
prepare() {
  local i=$1 home=$dir/run/$1 node=$dir/nodes/$1
  if [ $i -lt 2 ]; then
    copy "$dir/rust" "$home"
    mkdir -p "$home/node"
    cp "$node"/config/*.json "$node"/data/*.json "$home/node/"
  else
    copy "$dir/go" "$home"
    cp "$node"/config/*.json "$dir/nodes/genesis.json" "$home/config/"
    cp "$node"/data/*.json "$home/data/"
    sed -i 's/^allow_duplicate_ip = .*/allow_duplicate_ip = true/
      s/^addr_book_strict = .*/addr_book_strict = false/
      s/^pprof_laddr = .*/pprof_laddr = ""/
      s/^timeout_commit = .*/timeout_commit = "1s"/' "$home/config/config.toml"
    "$forkhub" state "$dir/nodes/genesis.json" "$home" || fail "no state for $i"
  fi
}
for i in 0 1 2 3; do prepare $i & done
wait
for i in 0 1 2 3; do
  ids[i]=$("$gaiad" comet show-node-id --home "$dir/nodes/$i")
done

trap 'kill "${pids[@]}" 2>/dev/null; wait' EXIT
start() {
  local i=$1 home=$dir/run/$1 peers=() j
  for j in 0 1 2 3; do [ "$j" = "$i" ] || peers+=("${ids[j]}@$(p2p "$j")"); done
  if [ "$i" -lt 2 ]; then
    "$gaia_rs" start --genesis "$dir/nodes/genesis.json" --state "$home" \
      --listen "tcp://$(p2p "$i")" --rpc-listen "$(rpc "$i")" --allow-duplicate-ip \
      --validator-key "$home/node/priv_validator_key.json" \
      --validator-state "$home/node/priv_validator_state.json" \
      "${peers[@]/#/--peer=}" >> "$dir/run/$i.log" 2>&1 &
  else
    "$gaiad" start --home "$home" --p2p.laddr "tcp://$(p2p "$i")" \
      --rpc.laddr "tcp://$(rpc "$i")" --p2p.pex=false --grpc.enable=false \
      --p2p.persistent_peers "$(IFS=,; echo "${peers[*]}")" \
      --minimum-gas-prices 0.005uatom >> "$dir/run/$i.log" 2>&1 &
  fi
  pids[i]=$!
}
height() {
  curl -s -m 2 "http://$(rpc "$1")/status" | grep -o '"latest_block_height":"[0-9]*"' |
    grep -o '[0-9]*' || echo 0
}
until_height() { # node, height
  for _ in $(seq 60); do [ "$(height "$1")" -ge "$2" ] && return; sleep 1; done
  fail "node $1 is at $(height "$1"), not $2"
}
heights() { echo "$1: $(for i in 0 1 2 3; do echo -n "$(height $i) "; done)"; }

cli=$dir/run/cli
mapfile -t users < <(grep -o '"address": "[^"]*"' "$dir/nodes/users.json" | cut -d'"' -f4)
mapfile -t keys < <(grep -o '"key": "[^"]*"' "$dir/nodes/users.json" | cut -d'"' -f4)
mapfile -t validators < "$dir/nodes/validators.txt"
for u in 0 1 2 3; do
  "$gaiad" keys import-hex "u$u" "${keys[u]}" --home "$cli" --keyring-backend test \
    > "$dir/run/cli.log" 2>&1 || fail "no key $u"
done
tx() { # user, node, arguments; the expected result is in `code`
  local u=$1 n=$2 out
  shift 2
  out=$("$gaiad" tx "$@" --from "u$u" --home "$cli" --keyring-backend test \
    --chain-id "$chain" --node "tcp://$(rpc "$n")" --offline -a "${accounts[u]}" \
    -s "${sequences[u]}" --gas "${gas:-900000}" --fees 60000uatom -y -o json 2>&1)
  if grep -q '"code":0' <<< "$out"; then
    sequences[u]=$((sequences[u] + 1))
    echo "$(grep -o '"txhash":"[^"]*"' <<< "$out" | cut -d'"' -f4) ${code:-0} $*" >> "$dir/run/sent"
  else
    fail "$n refused $*: $(grep -e '^Error' -e raw_log <<< "$out" | cut -c1-500)"
  fi
}
kill_node() { kill -9 "${pids[$1]}"; wait "${pids[$1]}" 2>/dev/null; }

for i in 0 1 2 3; do start $i; done
for i in 0 1 2 3; do until_height $i $((first + 1)); done
heights "all started"
for u in 0 1 2 3; do
  account=$("$gaiad" q auth account --home "$cli" "${users[u]}" --node "tcp://$(rpc 0)" -o json)
  accounts[u]=$(grep -o '"account_number": *"[0-9]*"' <<< "$account" | grep -o '[0-9]*')
  sequences[u]=0
  [ -n "${accounts[u]}" ] || fail "no account $u: $account"
done

cat > "$dir/run/proposal.json" << END
{"messages": [], "metadata": "A test", "deposit": "500000000uatom", "title": "A test", "summary": "A test"}
END
proposal=$("$gaiad" q gov proposals --home "$cli" --page-limit 1 --page-reverse -o json \
  --node "tcp://$(rpc 0)" | grep -o '"id": *"[0-9]*"' | grep -o '[0-9]*')
[ -n "$proposal" ] || fail "no proposals"
( # One user sends through one node of each kind that stays.
  for k in $(seq 40); do tx 3 $((k % 2 ? 1 : 3)) bank send "${users[3]}" "${users[0]}" "${k}uatom"; done
) & load=$!
gas=3000000 tx 0 0 gov submit-proposal "$dir/run/proposal.json"
tx 1 1 staking delegate "${validators[0]}" 5000000uatom
tx 2 2 feegrant grant "${users[2]}" "${users[0]}" --spend-limit 1000000uatom
tx 0 3 authz grant "${users[1]}" generic --msg-type /cosmos.bank.v1beta1.MsgSend
tx 1 0 staking redelegate "${validators[0]}" "${validators[2]}" 1000000uatom
tx 2 1 bank multi-send "${users[2]}" "${users[0]}" "${users[1]}" 1000uatom
sleep 3
kill_node 0
heights "killed 0"
tx 1 1 gov vote $((proposal + 1)) yes # which only those with a stake can
tx 1 2 staking unbond "${validators[0]}" 1000000uatom
tx 2 3 distribution fund-community-pool 7uatom
gas=3000000 tx 0 2 tokenfactory create-denom test
until_height 1 $(($(height 1) + 3))
start 0
until_height 0 "$(height 1)"
heights "0 is back"
kill_node 2
heights "killed 2"
tx 1 0 distribution withdraw-rewards "${validators[0]}"
denom="factory/${users[0]}/test"
tx 0 1 tokenfactory mint "1000$denom"
until_height 1 $(($(height 1) + 2))
tx 0 1 tokenfactory mint-to "${users[1]}" "29$denom"
tx 0 1 tokenfactory burn "11$denom"
code=11 tx 0 1 tokenfactory burn-from "${users[0]}" "2$denom"
code=3 tx 2 3 tokenfactory burn-from "${users[0]}" "1$denom"
until_height 1 $(($(height 1) + 2))
tx 0 1 tokenfactory modify-metadata "$denom" gtest "Initial display" 6
tx 0 1 tokenfactory change-admin "$denom" "${users[1]}"
until_height 1 $(($(height 1) + 2))
# The old admin can no longer change metadata or transfer authority.
code=3 tx 0 1 tokenfactory modify-metadata "$denom" gold "Former admin" 3
code=3 tx 0 1 tokenfactory change-admin "$denom" "${users[2]}"
tx 1 1 tokenfactory modify-metadata "$denom" gnew "New display" 9
tx 1 1 tokenfactory mint "53$denom"
until_height 1 $(($(height 1) + 2))
tx 2 3 ibc-transfer transfer transfer channel-141 \
  osmo1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmcn030 5uatom
code=5 tx 1 0 bank send "${users[1]}" "${users[2]}" 999999999999999uatom # too much
until_height 1 $(($(height 1) + 3))
start 2
until_height 2 "$(height 1)"
heights "2 is back"
wait $load || fail "user 3 could not go on"
newest=$(height 1)
for i in 0 1 2 3; do until_height $i $((newest + 2)); done
heights "the end"

while read -r hash expected what; do
  for i in 0 1 2 3; do
    curl -s "http://$(rpc $i)/tx?hash=0x$hash" | sed 's/"id":[-0-9]*,//' | md5sum
  done | sort -u | wc -l | grep -qx 1 || fail "different answers about $what"
  result=$(curl -s "http://$(rpc 0)/tx?hash=0x$hash")
  grep -q '"tx_result"' <<< "$result" || fail "not in a block: $what"
  code=$(grep -o '"tx_result":{"code":[0-9]*' <<< "$result" | grep -o '[0-9]*$')
  [ "$code" = "$expected" ] || fail "code $code, not $expected: $what"
  echo "code $code: $(cut -d' ' -f1,2 <<< "$what")" >> "$dir/run/results"
done < "$dir/run/sent"
sort "$dir/run/results" | uniq -c
python3 -I "$here/compare.py" "$first" "$chain" "$dir/run/sent" "$(rpc 0)" "$(rpc 1)" "$(rpc 2)" "$(rpc 3)"
