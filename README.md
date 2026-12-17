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

## Push service

`push/` holds `plutos-push`, which tells a phone "Your computer has a
question. Open Plutos to answer." while the Plutos app is closed. It is its
own program, so a relay bug can't reach its push keys and one crashing
doesn't stop the other. Design: pikko-os
`docs/design/2026-12-17-phone-notifications-design.md`.

**Not deployed, and it holds no keys yet:** for now every request answers
`off`. The Apple and Firebase senders come next.

    POST /push
    {"v":1,"platform":"apns"|"fcm","token":"…","kind":"question","expires_in_secs":540}

    200 {"result":"ok"}     handed to Apple or Firebase
    200 {"result":"gone"}   the token is no longer valid: forget it
    200 {"result":"busy"}   not sent now (a limit, or the push network said no for now)
    200 {"result":"off"}    this service has no keys for that platform
    400 {"error":"…"}       not-json, unknown-field, missing-field, bad-version,
                            bad-platform, bad-kind, bad-token, bad-expiry,
                            bad-body (the body could not be read in time)
    413 {"error":"too-large"}  body over 1 KiB

- **It builds the whole message.** The computer only picks `kind` (only
  `question`) and how long it stays valid (capped at 600 s; Apple and
  Firebase drop it after that). A push holds fixed key names for text the
  app shows, one collapse id, and nothing about the question: no id, no
  computer name, no count.
- **It keeps nothing.** No token list, no disk. Tokens are never logged
  (a test checks every path). Rate-limit counters live in memory, keyed by a
  hash of the token, and a restart loses only them.
- **Limits** (over any: `busy`): per token 3 at once, then 1 a minute, 30 a
  day (an APNs token counts the same in any case); per caller address (IPv6
  by /64) 60 a minute; per caller network (/24, IPv6 /48) 120 at once, then
  4 a second; 200 a second for everyone together. Starving everyone takes
  200 addresses in at least 50 networks. Unknown fields, kinds and bodies
  over 1 KiB are refused. A connection lives at most a minute.
- **A known gap:** a flood big enough to fill the token table can make the
  service forget one token's day count. That phone is then held only by 3
  at once, then 1 a minute, not 30 a day. Apple's own per-device limit
  still applies, and the push carries only the fixed text.

Run: `cargo run --release -p plutos-push -- --bind 127.0.0.1:8081`.
Environment: `PLUTOS_PUSH_BIND`, and `PLUTOS_PUSH_TRUST_FORWARDED_FOR=1`
behind a proxy that sets `X-Forwarded-For`, so each caller has its own limit.

**Deploying with `PLUTOS_PUSH_TRUST_FORWARDED_FOR=1`:**
- Keep the push port unpublished, so only the proxy reaches it.
- Set no `trusted_proxies` in Caddy. Caddy then replaces any
  `X-Forwarded-For` a caller sends instead of passing it on. Otherwise
  anyone could name their own address and get a fresh limit with each
  request.
- Expect a rare 502: the service closes each connection after a minute,
  and Caddy may send a request on a pooled connection just as it closes.
  The computer retries once, 30 s later.

`FakeSender` (in the library) records the exact request a real sender would
make; the link service's tests run the push service with it.

## Used by

`pikko-link`, the link service in pikko-os, runs this relay in its tests
(a git dependency pinned to a tag here).

## Licence

Apache-2.0. History before this repository lives in pikko-os under `core/pikko-relay`.
