# pikko-relay

A small relay for phone control. Rooms are named by a random 128-bit id
(32 lowercase hex characters). It copies binary WebSocket messages between
exactly two peers in a room and stores nothing: no disk, no database, no
account.

**Not deployed.** Running it anywhere is a separate decision.

## What it sees

The room id, message sizes and times. Everything inside the messages is
end-to-end encrypted by the two peers. It does not log ids, payloads or
addresses.

## Run

    cargo run -p pikko-relay -- --bind 127.0.0.1:8080

It speaks plain `ws`. Put TLS in front of it for `wss`. Environment:
`PIKKO_RELAY_BIND`, `PIKKO_RELAY_MAX_MESSAGE`, `PIKKO_RELAY_MSGS_PER_SEC`,
`PIKKO_RELAY_MSG_BURST`, `PIKKO_RELAY_BYTES_PER_SEC`,
`PIKKO_RELAY_BYTE_BURST`, `PIKKO_RELAY_MAX_ROOMS`.

Docker: `docker build -f pikko-relay/Dockerfile -t pikko-relay core`.

## Behaviour

- `GET /r/<id>` upgrades to a WebSocket; a bad id is 404, a third peer 409,
  too many rooms 503. `GET /healthz` answers `ok`.
- Text messages from a client close it (1003). The relay itself sends the
  other peer the text `peer-joined` or `peer-left` as a hint only.
- Limits: 256 KiB per message (1009), per room 40 messages/s (burst 80) and
  512 KiB/s (burst 2 MiB) (1008), 100000 rooms, ping every 30 s and a drop
  after 60 s of silence, and a slow peer is dropped, never buffered.
