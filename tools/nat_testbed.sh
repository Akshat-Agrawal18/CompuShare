#!/usr/bin/env bash
# Run real CompuShare binaries behind simulated home routers.
#
# Builds a small "internet" from Linux network namespaces: one machine with a
# public address running `compushare relay`, and three machines that each sit
# behind their own NAT router: two providers serving half the model each and
# one consumer. The consumer generates through the two providers, and the
# tokens are compared with one provider serving the whole model. Needs root
# (or CAP_NET_ADMIN), iproute2 and iptables. Nothing outside the namespaces is
# touched.
#
#   sudo tools/nat_testbed.sh [--nat cone|symmetric] [--psk] [--autonat] [--keep]
#
#   --nat cone       routers hole punching works through (default); the test
#                    requires a direct path between the home machines
#   --nat symmetric  routers that pick a new port for every destination; the
#                    traffic has to stay on the relay
#   --psk            swarm with a pre-shared network key (TCP only)
#   --autonat        do not tell the relay its public address; it has to
#                    find out from the other members
#   --keep           keep the logs
#
# Environment:
#   CS_BIN     compushare binary   (default target/release/compushare)
#   CS_ENGINE  cs-engine binary    (default engine/build/cs-engine)
#   CS_MODEL   llama or qwen2 GGUF, for example one from
#              tools/gen_tiny_model.py
#   CS_TOKENS  tokens to generate (default 24)
#
# This is a simulation: there is no added latency or loss, and Linux NAT is
# better behaved than some home routers.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
CS_BIN=${CS_BIN:-$ROOT/target/release/compushare}
CS_ENGINE=${CS_ENGINE:-$ROOT/engine/build/cs-engine}
CS_MODEL=${CS_MODEL:?set CS_MODEL to a llama or qwen2 GGUF}
NAT=cone
KEEP=0
PSK=()
AUTONAT=0
while [[ $# -gt 0 ]]; do
    case $1 in
        --nat) NAT=$2; shift 2 ;;
        --psk) PSK=(--psk); shift ;;
        --autonat) AUTONAT=1; shift ;;
        --keep) KEEP=1; shift ;;
        *) echo "unknown argument $1" >&2; exit 2 ;;
    esac
done
[[ $NAT == cone || $NAT == symmetric ]] || { echo "--nat is cone or symmetric" >&2; exit 2; }

WORK=$(mktemp -d)
PIDS=()
HOMES=(a b c)
P=cst$$ # namespace prefix, unique per run

cleanup() {
    local status=$?
    for pid in "${PIDS[@]:-}"; do [[ -n $pid ]] && kill "$pid" 2>/dev/null || true; done
    sleep 1
    for pid in "${PIDS[@]:-}"; do [[ -n $pid ]] && kill -9 "$pid" 2>/dev/null || true; done
    for ns in "$P-inet" "$P-pub" $(printf "$P-r%s $P-h%s " a a b b c c); do
        ip netns del "$ns" 2>/dev/null || true
    done
    if [[ $status -ne 0 ]]; then
        for f in "$WORK"/*.log; do
            [[ -f $f ]] || continue
            echo "----- $(basename "$f") (last 150 lines)" >&2
            grep -v "listening address=" "$f" | tail -150 >&2
        done
    fi
    if [[ $KEEP == 1 ]]; then echo "logs kept in $WORK" >&2; else rm -rf "$WORK"; fi
}
trap cleanup EXIT

in_ns() { local ns=$1; shift; ip netns exec "$P-$ns" "$@"; }

# --- topology ---------------------------------------------------------------
# inet: a bridge. pub: 11.0.0.10. Home X: router 11.0.0.2N / 192.168.N.1,
# host 192.168.N.2.
ip netns add "$P-inet"
in_ns inet ip link add br0 type bridge
in_ns inet ip link set br0 up

# Every interface gets its own hardware address. Left to udev, veth ends created
# under the same name can all get the same one, and the routers then steal each
# other's packets.
mac=0
veth() { # name peer
    mac=$((mac + 2))
    ip link add "$1" address "$(printf '02:00:00:00:00:%02x' "$mac")" \
        type veth peer name "$2" address "$(printf '02:00:00:00:00:%02x' $((mac + 1)))"
}

attach_wan() { # ns address
    veth "v${P}w" "v${P}b"
    ip link set "v${P}w" netns "$P-$1"
    ip link set "v${P}b" netns "$P-inet"
    in_ns inet ip link set "v${P}b" name "br-$1"
    in_ns inet ip link set "br-$1" master br0 up
    in_ns "$1" ip link set "v${P}w" name wan
    in_ns "$1" ip addr add "$2/24" dev wan
    in_ns "$1" ip link set wan up
    in_ns "$1" ip link set lo up
}

ip netns add "$P-pub"
attach_wan pub 11.0.0.10

n=0
for h in "${HOMES[@]}"; do
    n=$((n + 1))
    ip netns add "$P-r$h"
    ip netns add "$P-h$h"
    attach_wan "r$h" "11.0.0.2$n"
    veth "v${P}l" "v${P}h"
    ip link set "v${P}l" netns "$P-r$h"
    ip link set "v${P}h" netns "$P-h$h"
    in_ns "r$h" ip link set "v${P}l" name lan
    in_ns "r$h" ip addr add "192.168.$n.1/24" dev lan
    in_ns "r$h" ip link set lan up
    in_ns "h$h" ip link set "v${P}h" name eth0
    in_ns "h$h" ip addr add "192.168.$n.2/24" dev eth0
    in_ns "h$h" ip link set eth0 up
    in_ns "h$h" ip link set lo up
    in_ns "h$h" ip route add default via "192.168.$n.1"
    in_ns "r$h" sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward'
    random=()
    [[ $NAT == symmetric ]] && random=(--random-fully)
    in_ns "r$h" iptables -t nat -A POSTROUTING -o wan -j MASQUERADE "${random[@]}"
    # Like a home router: nothing unsolicited gets in, and it is dropped
    # silently (a reset would defeat hole punching).
    in_ns "r$h" iptables -A INPUT -i wan -m conntrack --ctstate NEW -j DROP
    in_ns "r$h" iptables -P FORWARD DROP
    in_ns "r$h" iptables -A FORWARD -i lan -o wan -j ACCEPT
    in_ns "r$h" iptables -A FORWARD -i wan -o lan -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
done

# --- nodes -------------------------------------------------------------------
declare -A NS=([pub]=pub [a]=ha [b]=hb [c]=hc)

cs() { # node args...
    local node=$1; shift
    in_ns "${NS[$node]}" env CS_ENGINE_BIN="$CS_ENGINE" \
        "$CS_BIN" --home "$WORK/$node" "$@"
}
spawn() { # node args...
    local node=$1; shift
    ip netns exec "$P-${NS[$node]}" env CS_ENGINE_BIN="$CS_ENGINE" \
        RUST_LOG="${CS_LOG:-info,libp2p=warn}" \
        "$CS_BIN" --home "$WORK/$node" "$@" >"$WORK/$node.log" 2>&1 &
    PIDS+=($!)
}
wait_for() { # node pattern seconds
    local i
    for ((i = 0; i < $3 * 2; i++)); do
        grep -q "$2" "$WORK/$1.log" 2>/dev/null && return 0
        sleep 0.5
    done
    echo "timed out waiting for \"$2\" from node $1" >&2
    return 1
}
field() { sed -n "s/^$1 *//p" | head -1; }

PUB=11.0.0.10
# Packets one router forwards in from another's address: proof that two home
# machines talk to each other and not through the public one.
count_from() { # router source-router-number
    in_ns "r$1" iptables -I FORWARD 1 -i wan -s "11.0.0.2$2"
}
direct_packets() { # router source-router-number
    in_ns "r$1" iptables -L FORWARD -v -x -n |
        awk -v s="11.0.0.2$2" '$3 == "" { next } $7 == s || $8 == s { n += $1 } END { print n + 0 }'
}
count_from c 1 # a -> c
count_from c 2 # b -> c
count_from b 1 # a -> b

for node in pub a b c; do
    cs "$node" init >/dev/null
    added=$(cs "$node" models add --name m "$CS_MODEL")
done
layers=$(sed -n 's/.*: \([0-9]*\) layers.*/\1/p' <<<"$added")
half=$((layers / 2))
sed -i 's/^wire_dtype = .*/wire_dtype = "f32"/' "$WORK/c/config/config.toml"
# The "machines" share this computer's cores, and spinning engine threads
# would make every timing meaningless.
for node in pub a b c; do
    sed -i 's/^threads = .*/threads = 1/' "$WORK/$node/config/config.toml"
done

PUBID=$(cs pub status | field "Peer id:")
cs pub swarm create --name lab "${PSK[@]}" \
    --bootstrap "/ip4/$PUB/tcp/4001/p2p/$PUBID" >/dev/null
for n in a b c; do
    role=provider
    [[ $n == c ]] && role=consumer
    key=$(cs "$n" status | field "Node key:")
    cs "$n" swarm join "$(cs pub swarm invite --key "$key" --role $role)" >/dev/null
done

external=()
if [[ $AUTONAT == 0 ]]; then
    external=(--external-address "/ip4/$PUB/tcp/4001")
    [[ ${#PSK[@]} == 0 ]] && external+=(--external-address "/ip4/$PUB/udp/4001/quic-v1")
fi
spawn pub relay "${external[@]}"
wait_for pub "Relay ready" 30
spawn a provide --model m --layers "0..$half"
spawn b provide --model m --layers "$half..$layers"
for n in a b; do
    wait_for "$n" "Provider ready" 180
    wait_for "$n" "Reachable from other networks through relay" 120
done

generate() { # log-name
    in_ns hc env CS_ENGINE_BIN="$CS_ENGINE" RUST_LOG="${CS_LOG:-info,libp2p=warn}" \
        timeout 600 "$CS_BIN" --home "$WORK/c" chat --model m --raw --verbose \
        --prompt "hello world" --temperature 0 --max-tokens "${CS_TOKENS:-24}" \
        >"$WORK/$1.out" 2>"$WORK/$1.log"
    grep "^\[tokens:" "$WORK/$1.log"
}

start=$SECONDS
tokens=$(generate chat)
took=$((SECONDS - start))
grep -E "prompt \+|first token|direct forwarding" "$WORK/chat.log"
route=$(sed -n 's/.*route \(.*\), failovers.*/\1/p' "$WORK/chat.log")
echo "generated through two providers behind $NAT NAT in ${took}s; route: $route"
ac=$(direct_packets c 1)
bc=$(direct_packets c 2)
ab=$(direct_packets b 1)
echo "packets straight between homes: a->c $ac, b->c $bc, a->b $ab"
if [[ $NAT == cone ]]; then
    [[ $ac -gt 0 && $bc -gt 0 ]] ||
        { echo "FAIL: the consumer never reached a provider directly" >&2; exit 1; }
else
    [[ $((ac + bc + ab)) == 0 ]] ||
        { echo "FAIL: symmetric NAT should not allow a direct path" >&2; exit 1; }
fi

# The same prompt with one public provider holding the whole model.
kill "${PIDS[1]}" "${PIDS[2]}"
wait "${PIDS[1]}" "${PIDS[2]}" 2>/dev/null || true
kill "${PIDS[0]}"
wait "${PIDS[0]}" 2>/dev/null || true
mv "$WORK/pub.log" "$WORK/relay.log"
spawn pub provide --model m --layers "0..$layers" \
    --listen /ip4/0.0.0.0/tcp/4001 --external-address "/ip4/$PUB/tcp/4001"
wait_for pub "Provider ready" 180
reference=$(generate reference)
if [[ $tokens != "$reference" ]]; then
    echo "FAIL: tokens differ from the single-provider run" >&2
    echo "  split:  $tokens" >&2
    echo "  single: $reference" >&2
    exit 1
fi
echo "$tokens"
echo "PASS ($NAT NAT${PSK:+, pre-shared key}$([[ $AUTONAT == 1 ]] && echo ", AutoNAT"))"
