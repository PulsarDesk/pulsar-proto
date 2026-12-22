# pulsar-proto — wire protocol

Shared **relay/transport wire format** (bincode), consumed as a **git dep** by
`relay` and `pulsar-core`. After pushing here, `cargo update` in consumers.
See the umbrella `../CLAUDE.md` for the product.

- `PROTOCOL_VERSION = 5` (v3 added `PeerFound.rate_cap_kbps`; **v4** added relay
  auth + the advertised E2E policy; **v5** added durable access keys).
- `ClientMsg` (client→relay): `Register{version,pubkey,name,auth}`, `Heartbeat`,
  `Connect{…,hello}`, `Accept{…,answer}`, `RelayData`, `Bye`.
- `RelayMsg` (relay→client): `Registered{…,e2e_required,auth_key}`, `HeartbeatAck`,
  `Incoming`, `PeerFound{…,rate_cap_kbps}`, `RelayData`, `Error(ErrCode)`,
  `AuthRequired{password,totp,nonce}`.
- **Relay auth (v4/v5):** `AuthProof{nonce,password,totp,key}`. The raw password never
  travels — only `password_proof()` = `SHA-256(nonce || password)`, bound to the relay's
  per-attempt challenge nonce. After the interactive factors succeed once, the relay
  issues an `auth_key` the client stores and replays via `AuthProof.key`, so a user is
  prompted only on a device's first connection. `ErrCode::BadAuth` = wrong credential.
- **Proof of possession (wire-additive, no version bump):** a client appends a
  `RegisterExt{pop}` after its encoded `Register` (`encode_register`; relays read it with
  `decode_client`, older relays ignore the trailing bytes). The relay answers a capable
  client with `RelayMsg::PopChallenge{nonce, relay_pk}` (index 7); the client re-sends
  `Register` with `PopProof{nonce, mac = pop_proof(X25519(sk, relay_pk), …)}`. A wrong proof
  gets `ErrCode::BadProof` (index 7). Only clients that sent the extension see either.
- **A session's data limit (wire-additive, no version bump):** a relay with one appends a
  `SessionExt{total_bytes}` to its encoded `PeerFound` and `Incoming` (`encode_session`; clients
  read it with `decode_relay`, older clients ignore the trailing bytes). After that many bytes
  of `RelayData` payloads, both directions together, the relay drops everything of the session;
  clients stop file copies in time, so that the picture stays.
- `PeerMsg` (peer↔peer, relay never sees it): `Punch`, `PunchAck`, `Data`,
  `KeepAlive`, `Hello/HelloAck{pubkey,salt}` (direct-IP, relay-less path).
  `Hello2/HelloAck2{pubkey,salt,eph,caps}` = forward-secret direct-IP handshake, appended
  after the v1 variants (wire-additive, no version bump; initiators also send legacy
  `Hello`). `CAP_PAKE` caps bit = peer speaks the PAKE session auth; `CAP_TOTP` = it can answer a host's 2FA (TOTP) challenge.
- Constants: `MAX_DATAGRAM` 1400, `DEFAULT_RELAY_PORT` 21116,
  `DEFAULT_NODE_PORT` 21118. `Token` compares constant-time (`ct_eq`).

**Scope note:** the in-session app protocol (`DataMsg` side channels, service
messages) is NOT here — it lives in pulsar-core `service/wire.rs`. Only add
types here if the *relay* must understand them.

Version-bump rule: any wire-incompatible change bumps `PROTOCOL_VERSION`; the
relay rejects old versions with a wire-compatible `ErrCode::Protocol` reply.

```bash
cargo test
```
