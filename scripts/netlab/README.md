# Network lab

Connects a host and a viewer across two simulated networks, each behind its own
router, NAT and firewall, using real STUN and the real TURN relay. The app runs
without a window (`--pathlab`, only in builds with `--features test-hooks`, see
`app/src/mdp/lab.rs`). Each run checks that both ends connect and reports the path
(direct or relayed, and how the relay is reached), the time to connect, the round
trip time, and a 4 MB transfer.

Network profiles (`netlab.sh`):

| profile   | what it is |
|-----------|------------|
| `cone`    | port-preserving NAT (most home routers) |
| `sym`     | symmetric NAT, a new random port for each destination (carriers, some offices) |
| `noudp`   | no UDP out except DNS (corporate networks) |
| `tcp443`  | only TCP 443 out, plus DNS (strict corporate and hotel networks) |
| `udpturn` | UDP only to the TURN ports 3478/53/443, symmetric NAT |

The two sites share the machine's public address, and Docker does not loop that
address back. So no direct path between them exists, and every connection has to go
through TURN. That is exactly what the lab tests.

```bash
docker build -t mdlab scripts/netlab
docker run -d --name mdlab1 --privileged -v "$PWD":/src -v mdtarget:/target \
  -e CARGO_TARGET_DIR=/target -w /src/app mdlab sleep infinity
docker exec mdlab1 cargo build --release --features test-hooks
docker exec mdlab1 /src/scripts/netlab/matrix.sh /lab/out        # all 25 pairs
docker exec mdlab1 /src/scripts/netlab/netlab.sh case sym noudp  # one pair: host, viewer
```

Options (environment variables):

- `BIN_HOST` / `BIN_VIEW`: run one end with another build, for example an older version.
- `HOST_ENV` / `VIEW_ENV`: extra environment for one end, such as `LAB_NOTURN=1` (no
  relay) or `LAB_HOLD=400` (keep the session up past the 5-minute TURN permission lifetime).
