#!/bin/bash
# TRIAL ONLY. Two nodes behind two NATs and a relay, in the network namespaces
# of one privileged container. Usage: lab.sh <scenario>. Binaries are in $BIN.
#
#   A 10.0.1.2 -- natA 203.0.113.11 --+-- relay 203.0.113.1
#   B 10.0.2.2 -- natB 203.0.113.12 --+
#
# Each public leg delays 10 ms, so A to B is 40 ms and a node to the relay 20 ms.
set -u
BIN=${BIN:-/target/release}
W=$(mktemp -d); cd "$W"
in_() { local ns=$1; shift; ip netns exec "$ns" "$@"; }

net() { # net <kind of natA> <kind of natB>; kind is easy or hard
  for n in pub natA natB A B; do ip netns add $n; in_ $n ip link set lo up; done
  in_ pub ip link add br0 type bridge; in_ pub ip addr add 203.0.113.1/24 dev br0; in_ pub ip link set br0 up
  local i=1 kind
  for x in A B; do
    kind=$1; shift
    ip link add w$x type veth peer name p$x
    ip link set w$x netns nat$x; ip link set p$x netns pub
    in_ pub ip link set p$x master br0; in_ pub ip link set p$x up
    in_ nat$x ip addr add 203.0.113.1$i/24 dev w$x; in_ nat$x ip link set w$x up
    ip link add l$x type veth peer name eth0 netns $x
    ip link set l$x netns nat$x
    in_ nat$x ip addr add 10.0.$i.1/24 dev l$x; in_ nat$x ip link set l$x up
    in_ $x ip addr add 10.0.$i.2/24 dev eth0; in_ $x ip link set eth0 up
    in_ $x ip route add default via 10.0.$i.1
    in_ nat$x sysctl -qw net.ipv4.ip_forward=1
    local how=""; [ "$kind" = hard ] && how="--random-fully"
    in_ nat$x iptables -t nat -A POSTROUTING -o w$x -j MASQUERADE $how
    in_ nat$x iptables -A FORWARD -i w$x -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    in_ nat$x iptables -A FORWARD -i w$x -j DROP
    # As a home router does. Without it the box itself answers a peer's early
    # probe, and conntrack then gives the node's own flow another port.
    in_ nat$x iptables -A INPUT -i w$x -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    in_ nat$x iptables -A INPUT -i w$x -j DROP
    in_ nat$x tc qdisc add dev w$x root netem delay 10ms limit 20000 || echo "no netem"
    in_ pub tc qdisc add dev p$x root netem delay 10ms limit 20000
    i=$((i+1))
  done
}
block_udp()   { in_ natA iptables -I FORWARD -p udp -j DROP; in_ natA conntrack -F 2>/dev/null; }
unblock_udp() { in_ natA iptables -D FORWARD -p udp -j DROP; }
# No in_ here: a function in the background is a subshell, and killing that leaves the relay running.
relay_start() { ip netns exec pub $BIN/trial-relay --ip 203.0.113.1 --port 443 --dir "$W" "$@" >> relay.log 2>&1 & }
relay_up() { relay_start "$@"; sleep 0.7; relay_state; }
relay_down() { pkill -9 -x trial-relay; sleep 0.2; relay_state; }
relay_state() { echo "   relay sockets: $(in_ pub ss -Hlntu sport = :443 | wc -l)"; }
at() { ( sleep "$1"; shift; echo "   [$(date +%T.%N | cut -c1-11)] $*"; "$@" ) & }
R="--relay https://203.0.113.1:443 --quic-port 443 --root $W/relay.der"
ids() { IDA=$($BIN/trial-node id --key a.key); IDB=$($BIN/trial-node id --key b.key); }
listen() { in_ B $BIN/trial-node listen --key b.key --peer $IDA "$@" > b.log 2>&1 & LB=$!; sleep 1.5; }
dial() { in_ A $BIN/trial-node dial --key a.key --peer $IDB "$@" 2>&1; }

case $1 in
today)      net easy easy; ids; listen --wire quic --bind 0.0.0.0:7777
            for w in quic tcp; do echo "$w:"; dial --wire $w --addr 203.0.113.12:7777; done;;
easy)       net easy easy; ids; relay_up; listen --wire iroh $R; dial --wire iroh $R --watch 12 --mib 32;;
easy-hard)  net easy hard; ids; relay_up; listen --wire iroh $R; dial --wire iroh $R --watch 15;;
hard)       net hard hard; ids; relay_up; listen --wire iroh $R; dial --wire iroh $R --watch 15 --mib 32;;
no-udp)     net easy easy; block_udp; ids; relay_up; listen --wire iroh $R; dial --wire iroh $R --watch 10 --mib 32;;
rounds)     net easy easy; ids; relay_up; listen --wire iroh $R; dial --wire iroh $R --rounds 20 --watch 1;;
to-direct)  net easy easy; block_udp; ids; relay_up; listen --wire iroh $R
            at 8 unblock_udp; dial --wire iroh $R --watch ${2:-160}
            echo "control, the same node started again on the open network:"; dial --wire iroh $R --watch 3;;
to-relay)   net easy easy; ids; relay_up; listen --wire iroh $R
            at 8 block_udp; dial --wire iroh $R --watch 60;;
relay-dies-direct) net easy easy; ids; relay_up; listen --wire iroh $R; at 8 relay_down
            dial --wire iroh $R --watch 45;;
relay-dies-relayed) net easy easy; block_udp; ids; relay_up; listen --wire iroh $R; at 8 relay_down
            dial --wire iroh $R --watch 50;;
relay-blip) net easy easy; block_udp; ids; relay_up; listen --wire iroh $R
            at 8 relay_down; at 13 relay_up
            dial --wire iroh $R --watch 45;;
both-down)  net easy easy; block_udp; ids; relay_up; relay_down; listen --wire iroh $R; dial --wire iroh $R;;
allowlist)  net easy easy; ids; IDC=$($BIN/trial-node id --key c.key)
            relay_up --allow "$IDA,$IDB"; listen --wire iroh $R; dial --wire iroh $R
            echo "not on the list:"; in_ A $BIN/trial-node dial --key c.key --peer $IDB --wire iroh $R 2>&1 | grep -v ERROR
            sort relay.log | uniq -c | sed "s/$IDA/A/;s/$IDB/B/;s/$IDC/C/";;
stranger)   net easy easy; ids; relay_up; listen --wire iroh $R
            echo "stranger dials B through the relay:"
            in_ natA tcpdump -nni wA udp and host 203.0.113.12 > udp.log 2>/dev/null & sleep 0.5
            in_ A $BIN/trial-node dial --key c.key --peer $IDB --wire iroh $R 2>&1 | tail -3
            sleep 1; echo "UDP packets between the stranger and B: $(grep -c UDP udp.log)"; echo "B log:"; cat b.log
            echo "control, the paired node dials B:"; dial --wire iroh $R | grep -v ERROR; sleep 1
            echo "UDP packets now: $(grep -c UDP udp.log)";;
forwarded)  # Today's wires can only cross natB when it forwards a port. This is the baseline.
            w=$2; net easy easy; ids
            for p in udp tcp; do in_ natB iptables -t nat -A PREROUTING -i wB -p $p --dport 7777 -j DNAT --to 10.0.2.2:7777
              in_ natB iptables -I FORWARD -p $p --dport 7777 -j ACCEPT; done
            relay_up; [ $w = iroh ] && X="$R" || X=""; listen --wire $w --bind 0.0.0.0:7777 $X
            dial --wire $w $X --addr 203.0.113.12:7777 --rounds 20 --watch 8 --mib 64;;
idle)       net easy easy; [ "${2:-}" = relayed ] && block_udp; ids; relay_up
            X="--wire iroh $R"; Y=""
            case ${2:-} in quic|tcp) X="--wire $2"; Y="--addr 203.0.113.12:7777"
              for p in udp tcp; do in_ natB iptables -t nat -A PREROUTING -i wB -p $p --dport 7777 -j DNAT --to 10.0.2.2:7777
              in_ natB iptables -I FORWARD -p $p --dport 7777 -j ACCEPT; done;; esac
            listen $X --bind 0.0.0.0:7777; dial $X $Y --watch 5 --idle 45 & sleep 14
            c() { cat /sys/class/net/eth0/statistics/$1; }; export -f c
            s() { in_ A bash -c 'mount -t sysfs s /sys 2>/dev/null; cat /sys/class/net/eth0/statistics/{rx_bytes,tx_bytes,rx_packets,tx_packets}' | tr '\n' ' '; }
            p=$(pgrep -f "trial-node dial" | tail -1); cpu() { awk '{print $14+$15}' /proc/$p/stat; }
            a=($(s)); ca=$(cpu); sleep 30; b=($(s)); cb=$(cpu)
            echo "30 s idle: rx $((b[0]-a[0])) B, tx $((b[1]-a[1])) B, packets $((b[2]-a[2]))+$((b[3]-a[3])), cpu $((cb-ca))0 ms, rss $(awk '/VmRSS/{print $2}' /proc/$p/status) kB"; wait %3 2>/dev/null;;
daemons)    # Two real `fabric serve`, paired by id alone, first as today and then with a relay.
            net easy easy; [ "${2:-}" = relayed ] && block_udp
            # ip netns exec has its own mounts, so both nodes can have the home /root (ADR 0011).
            h() { echo "mount --bind $W/$1 /root; export HOME=/root; exec env"; }
            f() { local x=$1; shift; in_ $x bash -c "$(h $x) \"\$@\"" - $BIN/fabric --no-color "$@" 2>&1; }
            up() { for x in A B; do ip netns exec $x bash -c "$(h $x) \"\$@\"" - "$@" $BIN/fabric serve > serve-$x.log 2>&1 & done; sleep 3; }
            down() { pkill -INT -x fabric; sleep 1.5; pkill -9 -x fabric; }
            rss() { for p in $(pgrep -x fabric); do echo "   serve rss $(awk '/VmRSS/{print $2}' /proc/$p/status) kB, threads $(ls /proc/$p/task | wc -l)"; done; }
            t() { local s=$(date +%s%N); "$@"; echo "   exit $? after $(( ($(date +%s%N)-s)/1000000 )) ms"; }
            # A stand-in harness: the move is what is tried here, no agent runs.
            printf '#!/bin/sh\n[ "$1" = --version ] && echo "2.0.0 (Claude Code)"; exit 0\n' > /usr/local/bin/claude; chmod +x /usr/local/bin/claude
            mkdir -p A B; up
            IA=$(f A node id | grep -oE 'fab1[a-z0-9]+' | head -1); IB=$(f B node id | grep -oE 'fab1[a-z0-9]+' | head -1)
            f A node add $IB; f B node add $IA
            echo "== today"; sleep 5; rss; t f A node ping $IB; down
            relay_up; up FABRIC_TRIAL_RELAY=203.0.113.1:443 FABRIC_TRIAL_ROOT=$W/relay.der
            echo "== with a relay, same keys and same pairing"
            echo "   same ids: $([ "$IA $IB" = "$(f A node id | grep -oE 'fab1[a-z0-9]+' | head -1) $(f B node id | grep -oE 'fab1[a-z0-9]+' | head -1)" ] && echo yes || echo no)"
            t f A node ping $IB; t f A node ping $IB; t f B node ping $IA
            git init -q repo; (cd repo; git config user.email t@example.com; git config user.name t; head -c 20000000 /dev/urandom > blob; git add .; git commit -qm one)
            t f A job new --repo $W/repo --goal "trial"
            J=$(f A job ls | grep -oE '01[0-9A-Z]{24}' | head -1); echo "   job $J"
            t f A job move $J --to $IB --force; echo "-- jobs on B"; f B job ls; sleep 5; rss
            tail -n 5 serve-A.log; tail -n 5 serve-B.log; down;;
contacts)   net easy easy; ids; relay_up
            in_ A tcpdump -nni eth0 > cap.log 2>/dev/null & in_ A tcpdump -nni lo port 53 > dns.log 2>/dev/null & sleep 0.5
            listen --wire iroh $R; dial --wire iroh $R --watch 20; sleep 0.5
            echo "addresses A sent to:"; grep -oE '10\.0\.1\.2\.[0-9]+ > [0-9.]+' cap.log | awk '{sub(/\.[0-9]+$/,"",$3); print $3}' | sort | uniq -c
            echo "other traffic:"; grep -vE '203\.0\.113|10\.0\.1' cap.log | head; echo "dns: $(wc -l < dns.log)";;
esac
kill $(jobs -p) 2>/dev/null
exit 0
