# plutos-relay

The relay behind **control from your phone** in [Plutos OS](https://github.com/plutos-operating-system/plutos-os).
A computer running Plutos and a paired phone both connect *out* to the relay,
so phone control works from anywhere: home PCs behind a router and cloud
computers alike, with no open ports.

Rooms are named by a random 128-bit id (32 lowercase hex characters). It copies
binary WebSocket messages between exactly two peers in a room and stores
nothing: no disk, no database, no account.

**Not deployed yet.** The Plutos project will run one free public relay; anyone can also run their own and point Plutos at it (Settings, phone control: the relay address).

## What it sees

The room id, message sizes and times. Everything inside the messages is
end-to-end encrypted by the two peers (Noise `XXpsk3` to pair, `IK` after; see
the pairing and key model in pikko-os, `docs/design/2026-12-13-phone-control-pairing-and-keys.md`).
It does not log ids, payloads or addresses, and it holds no keys.

## Run

    cargo run --release -- --bind 127.0.0.1:8080

It speaks plain `ws`. Put TLS in front of it for `wss`. Environment:
`PLUTOS_RELAY_BIND`, `PLUTOS_RELAY_MAX_MESSAGE`, `PLUTOS_RELAY_MSGS_PER_SEC`,
`PLUTOS_RELAY_MSG_BURST`, `PLUTOS_RELAY_BYTES_PER_SEC`,
`PLUTOS_RELAY_BYTE_BURST`, `PLUTOS_RELAY_MAX_ROOMS`.

Docker:

    docker build -t plutos-relay .
    docker run --rm -p 8080:8080 plutos-relay

`scripts/image-test.sh` builds the image and checks that it answers `/healthz`,
runs as a normal user and writes nothing to disk.

## Deploy

`deploy/` runs the relay behind [Caddy](https://caddyserver.com/), which gets
and renews the TLS certificate, so phones and computers connect with `wss://`.
On a small Linux server with Docker, a public name pointing at it, and ports
80 and 443 open:

    git clone https://github.com/plutos-operating-system/plutos-relay
    cd plutos-relay/deploy
    RELAY_HOST=relay.example.org docker compose up -d --build
    curl https://relay.example.org/healthz    # ok

The containers run read-only, with no extra privileges, and neither the relay
nor the proxy writes an access log. One small server (1–2 cores, 2 GB) is
plenty: the relay holds only open connections and copies bytes.

## Behaviour

- `GET /r/<id>` upgrades to a WebSocket; a bad id is 404, a third peer 409,
  too many rooms 503. `GET /healthz` answers `ok`.
- Text messages from a client close it (1003). The relay itself sends the
  other peer the text `peer-joined` or `peer-left` as a hint only.
- Limits: 256 KiB per message (1009), per room 40 messages/s (burst 80) and
  512 KiB/s (burst 2 MiB) (1008), 100000 rooms, ping every 30 s and a drop
  after 60 s of silence, and a slow peer is dropped, never buffered.

## Used by

`pikko-link`, the link service in pikko-os, runs this relay in its tests
(a git dependency pinned to a tag here).

## Licence

Apache-2.0. History before this repository lives in pikko-os under `core/pikko-relay`.
