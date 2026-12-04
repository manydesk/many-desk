#!/usr/bin/env bash
# Network lab for MDP connections (runs as root inside a privileged Linux container).
#
#   site A: 10.10.1.2 (ns hA) — router rA (NAT) — 172.31.1.2 ┐
#                                                            ├─ container ns ── internet
#   site B: 10.10.2.2 (ns hB) — router rB (NAT) — 172.31.2.2 ┘
#
# Each router gets a NAT type and a firewall profile:
#   cone     port-preserving NAT, replies allowed (most home routers)
#   sym      a new random port per destination (symmetric NAT: carriers, some offices)
#   noudp    no UDP out except DNS (corporate networks)
#   tcp443   only TCP 443 out, plus DNS (strict corporate / hotel networks)
#   udpturn  UDP out only to Cloudflare TURN's ports 3478/53/443, symmetric NAT
#
#   netlab.sh setup
#   netlab.sh case <hostProfile> <viewerProfile> [label]   → one JSON line per side
#   netlab.sh lan                                          → both ends on site A
# Env: BIN (the manydesk binary; BIN_HOST/BIN_VIEW for one end, e.g. an older build),
# OUT (results dir), HOST_ENV/VIEW_ENV (extra env: LAB_NOTURN=1, LAB_HOLD=<secs>).
set -uo pipefail
BIN=${BIN:-/target/release/manydesk}
OUT=${OUT:-/lab/out}
mkdir -p "$OUT"

setup() {
  sysctl -qw net.ipv4.ip_forward=1
  local wan
  wan=$(ip route | awk '/default/ {print $5; exit}')
  iptables -t nat -C POSTROUTING -s 172.31.0.0/16 -o "$wan" -j MASQUERADE 2>/dev/null ||
    iptables -t nat -A POSTROUTING -s 172.31.0.0/16 -o "$wan" -j MASQUERADE
  for s in 1 2; do
    local L; L=$([ $s = 1 ] && echo A || echo B)
    ip netns del r$L 2>/dev/null; ip netns del h$L 2>/dev/null
    ip netns add r$L; ip netns add h$L
    ip link del w$L 2>/dev/null
    ip link add w$L type veth peer name wan netns r$L
    ip addr add 172.31.$s.1/24 dev w$L; ip link set w$L up
    ip -n r$L addr add 172.31.$s.2/24 dev wan; ip -n r$L link set wan up; ip -n r$L link set lo up
    ip -n r$L route add default via 172.31.$s.1
    ip link add lan$L netns r$L type veth peer name eth0 netns h$L
    ip -n r$L addr add 10.10.$s.1/24 dev lan$L; ip -n r$L link set lan$L up
    ip -n h$L addr add 10.10.$s.2/24 dev eth0; ip -n h$L link set eth0 up; ip -n h$L link set lo up
    ip -n h$L route add default via 10.10.$s.1
    ip netns exec r$L sysctl -qw net.ipv4.ip_forward=1
    mkdir -p /etc/netns/h$L; echo "nameserver 1.1.1.1" > /etc/netns/h$L/resolv.conf
  done
}

# profile <A|B> <kind>
profile() {
  local r=r$1 kind=$2
  ip netns exec $r iptables -t nat -F; ip netns exec $r iptables -F FORWARD; ip netns exec $r iptables -P FORWARD ACCEPT
  ip netns exec $r conntrack -F 2>/dev/null
  local nat="-j MASQUERADE"
  case $kind in sym|udpturn) nat="-j MASQUERADE --random-fully" ;; esac
  ip netns exec $r iptables -t nat -A POSTROUTING -o wan $nat
  local F="ip netns exec $r iptables -A FORWARD -i lan$1"
  ip netns exec $r iptables -A FORWARD -i wan -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  ip netns exec $r iptables -A FORWARD -i wan -j DROP
  case $kind in
    cone|sym) ;;
    noudp)
      $F -p udp --dport 53 -d 1.1.1.1 -j ACCEPT; $F -p udp -j DROP ;;
    tcp443)
      $F -p udp --dport 53 -d 1.1.1.1 -j ACCEPT; $F -p tcp --dport 443 -j ACCEPT; $F -j DROP ;;
    udpturn)
      $F -p udp --dport 53 -d 1.1.1.1 -j ACCEPT
      $F -p udp -m multiport --dports 3478,53,443 -j ACCEPT; $F -p udp -j DROP ;;
    *) echo "unknown profile $kind" >&2; exit 2 ;;
  esac
}

# side <A|B> <host|viewer> <dir> <extra env>
side() {
  local bin=$BIN
  [ $2 = host ] && bin=${BIN_HOST:-$BIN}
  [ $2 = viewer ] && bin=${BIN_VIEW:-$BIN}
  ip netns exec h$1 env RUST_BACKTRACE=1 $4 "$bin" --pathlab $2 "$3" > "$3/$2.json" 2> "$3/$2.log"
}

run_case() {
  local hp=$1 vp=$2 label=${3:-$1-$2}
  setup; profile A "$hp"; profile B "$vp"
  local d=/lab/run/$label; rm -rf "$d"; mkdir -p "$d"
  side A host "$d" "${HOST_ENV:-}" & local hpid=$!
  side B viewer "$d" "${VIEW_ENV:-}" & local vpid=$!
  wait $vpid; wait $hpid
  python3 - "$d" "$label" "$hp" "$vp" <<'EOF' | tee -a "$OUT/results.jsonl"
import json, sys
d, label, hp, vp = sys.argv[1:]
def load(n):
    try: return json.loads(open(f"{d}/{n}.json").read().strip().splitlines()[-1])
    except Exception as e: return {"ok": False, "error": f"no output ({e})"}
h, v = load("host"), load("viewer")
print(json.dumps({"case": label, "host_net": hp, "viewer_net": vp, "ok": bool(v.get("ok")) and bool(h.get("ok")),
  "viewer": {k: v.get(k) for k in ("ok","error","path","relay","via","open_ms","prep_ms","rtt_ms","mbps","cands")},
  "host": {k: h.get(k) for k in ("ok","error","path","relay","via","open_ms","prep_ms","bytes_in","cands")}}))
EOF
}

case ${1:-} in
  setup) setup ;;
  case) shift; run_case "$@" ;;
  lan)
    profile A cone
    d=/lab/run/lan; rm -rf "$d"; mkdir -p "$d"
    side A host "$d" "" & p=$!; side A viewer "$d" ""; wait $p
    cat "$d/host.json" "$d/viewer.json" ;;
  *) sed -n 2,22p "$0" ;;
esac
