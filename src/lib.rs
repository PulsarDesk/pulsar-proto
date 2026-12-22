//! Pulsar wire protocol — shared by the relay server and the desktop app.
//!
//! Transport is UDP datagrams; each datagram carries exactly one
//! bincode-encoded message. Control/signaling flows client <-> relay; hole-punch
//! and media flow peer <-> peer once a direct path is established, or are
//! tunnelled through the relay as [`ClientMsg::RelayData`] / [`RelayMsg::RelayData`]
//! when P2P fails.
//!
//! The relay only ever sees opaque handshake/cipher blobs — it never holds the
//! session keys (see `pulsar-core`'s crypto module), so the relay is a
//! zero-knowledge forwarder.

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Bumped on any incompatible wire change.
///
/// v2: handshake blobs now carry a 32-byte per-session salt alongside the static
/// X25519 public key (relay-path `hello`/`answer` blobs become `pubkey || salt`;
/// direct-IP `Hello`/`HelloAck` gain a `salt` field). This binds the data key to
/// the specific session and fixes cross-session key/nonce reuse — both ends must
/// run v2 code (they are rebuilt together).
///
/// v3: [`RelayMsg::PeerFound`] carries `rate_cap_kbps` — the relay's per-session
/// forwarding rate cap (0 = unlimited), so a relayed client can start its encoder at
/// or below the cap instead of blasting its full target into a throttled pipe and
/// waiting for the loss-driven ABR to converge down. bincode is positional, so the
/// added field is an incompatible wire change → both ends must run v3 (rebuilt
/// together; the relay rejects a mismatched-version Register up front).
///
/// v4: **relay authentication + advertised E2E policy.** [`ClientMsg::Register`]
/// gains `auth: Option<AuthProof>`; [`RelayMsg::Registered`] gains `e2e_required`;
/// a new [`RelayMsg::AuthRequired`] challenges a client whose registration is missing
/// or has stale auth (it carries a per-attempt `nonce` so the password proof is never
/// the raw password and can't be trivially replayed), and a new [`ErrCode::BadAuth`]
/// reports a wrong credential. All additive, all behind the version gate — the relay
/// still rejects a mismatched-version Register up front. A relay with no auth policy
/// configured behaves exactly as v3 (no challenge; `e2e_required` = false).
///
/// v5: **durable access keys.** Once a device satisfies the relay's interactive factors,
/// the relay issues [`RelayMsg::Registered::auth_key`]; the client stores it and replays
/// it in [`AuthProof::key`] on every later registration, so the password/2FA prompt
/// appears on a device's FIRST connection and never again — until the operator changes
/// the relay's credentials, which invalidates every key at once. Additive and
/// version-gated like v4.
pub const PROTOCOL_VERSION: u16 = 5;

/// Conservative MTU-safe datagram payload size.
pub const MAX_DATAGRAM: usize = 1400;

/// The relay's default UDP port (mirrors the design's `:21116`).
pub const DEFAULT_RELAY_PORT: u16 = 21116;

/// Default UDP port a host advertises for direct (relay-less) IP connects when the
/// typed target is a bare IP with no port and the peer isn't in the LAN beacon.
/// Sits next to the relay (:21116) and discovery (:21117).
pub const DEFAULT_NODE_PORT: u16 = 21118;

/// A 9-digit device identity assigned by the relay, e.g. `482913056`
/// (shown to users grouped as `482 913 056`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub u32);

impl DeviceId {
	pub const MIN: u32 = 100_000_000;
	pub const MAX: u32 = 999_999_999;

	/// Construct from a raw number, validating the 9-digit range.
	pub fn new(n: u32) -> Option<Self> {
		if (Self::MIN..=Self::MAX).contains(&n) {
			Some(Self(n))
		} else {
			None
		}
	}

	/// A uniformly random valid id.
	pub fn random(rng: &mut impl rand::Rng) -> Self {
		Self(rand::RngExt::random_range(rng, Self::MIN..=Self::MAX))
	}

	/// Grouped display form: `482 913 056`. Derived `Deserialize` performs no range
	/// validation, so wire data can carry an out-of-range id (e.g. `DeviceId(5)`) —
	/// fall back to the plain number instead of panicking on the 9-digit slicing
	/// (the `Debug` impl calls this on every decoded message that gets logged).
	pub fn grouped(&self) -> String {
		let s = self.0.to_string();
		if !(Self::MIN..=Self::MAX).contains(&self.0) {
			return s;
		}
		format!("{} {} {}", &s[0..3], &s[3..6], &s[6..9])
	}

	/// Parse from either grouped (`482 913 056`) or plain (`482913056`) text.
	pub fn parse(s: &str) -> Option<Self> {
		let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
		digits.parse::<u32>().ok().and_then(Self::new)
	}
}

impl std::fmt::Display for DeviceId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl std::fmt::Debug for DeviceId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "DeviceId({})", self.grouped())
	}
}

/// Opaque per-registration auth token (random 16 bytes). The client must echo it
/// back on every subsequent message so the relay can authenticate the sender.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token(pub [u8; 16]);

impl Token {
	pub fn random(rng: &mut impl rand::Rng) -> Self {
		let mut b = [0u8; 16];
		rng.fill_bytes(&mut b);
		Self(b)
	}

	pub fn to_hex(self) -> String {
		self.0.iter().map(|b| format!("{b:02x}")).collect()
	}

	/// Constant-time equality. Unlike the derived `PartialEq` (a byte-wise
	/// compare that short-circuits at the first mismatch), this examines every
	/// byte regardless of where they differ, so the time taken does not leak how
	/// many leading bytes matched. Use this — not `==` — for authentication
	/// checks where an attacker can observe reply timing.
	pub fn ct_eq(&self, other: &Token) -> bool {
		let mut diff = 0u8;
		for i in 0..self.0.len() {
			diff |= self.0[i] ^ other.0[i];
		}
		diff == 0
	}
}

impl std::fmt::Debug for Token {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// Don't leak the whole token in logs.
		write!(f, "Token({}…)", &self.to_hex()[..8])
	}
}

/// Proof a client sends to satisfy a relay's authentication policy (v4). Built in
/// response to a [`RelayMsg::AuthRequired`] challenge. The raw password is NEVER put
/// on the (plaintext UDP) control wire: only `SHA-256(nonce || password)` is sent, so
/// a passive observer learns neither the password nor a proof reusable under a fresh
/// nonce. The TOTP code is a short-lived one-time value by construction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProof {
	/// Echo of the challenge nonce from [`RelayMsg::AuthRequired`]. Binds this proof to
	/// one challenge so the relay can reject a stale/forged nonce. Unused (and ignored)
	/// when `key` alone is presented — an access key is not challenge-bound.
	pub nonce: [u8; 16],
	/// `SHA-256(nonce || password)` when the relay requires a password; `None` otherwise.
	pub password: Option<[u8; 32]>,
	/// The current TOTP (RFC 6238) code, 6–8 ASCII digits, when the relay requires 2FA.
	pub totp: Option<String>,
	/// A previously issued **access key** ([`RelayMsg::Registered::auth_key`]). Presented
	/// on every later registration so the user is asked for their password/2FA exactly
	/// once per device. Tried before the interactive factors: when it validates, the relay
	/// registers the device without a challenge. v5 wire addition.
	pub key: Option<String>,
}

/// A negotiated connection between two peers. Random, chosen by the requester.
pub type SessionId = u64;

/// X25519 public key (handshake material the relay forwards but never uses).
pub type PublicKey = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrCode {
	TargetOffline,
	BadToken,
	NotRegistered,
	Protocol,
	RelayFull,
	/// The client's [`ClientMsg::Register`] `version` is incompatible with the
	/// relay's [`PROTOCOL_VERSION`]. Registration is refused so a version mismatch
	/// surfaces as a clear "update required" error instead of a later, misleading
	/// rendezvous/handshake timeout. Appended last so existing variant indices
	/// (bincode serializes enums by index) stay stable on the wire.
	IncompatibleVersion,
	/// A supplied [`AuthProof`] was wrong (bad password proof or bad TOTP) — the relay
	/// requires authentication and this credential did not satisfy it. Distinct from
	/// [`RelayMsg::AuthRequired`], which asks for a credential the client did not send.
	/// Appended last (index 6) so earlier variant indices stay stable on the wire; only
	/// v4 clients — the only ones a v4 relay ever auth-challenges — need to decode it.
	BadAuth,
	/// A [`PopProof`] did not prove possession of the registering public key. Appended last
	/// (index 7); only clients that sent a [`RegisterExt`] ever receive it.
	BadProof,
}

/// Wire-additive extension appended AFTER an encoded [`ClientMsg::Register`] (see
/// [`encode_register`] / [`decode_client`]). Its presence tells the relay the client can
/// prove possession of its key; bincode ignores trailing bytes, so a relay that predates it
/// decodes the `Register` and ignores the extension.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterExt {
	/// The answer to a [`RelayMsg::PopChallenge`]; `None` until the relay asks.
	pub pop: Option<PopProof>,
}

/// Proof that the registering client holds the private key of `Register.pubkey`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopProof {
	/// Echo of [`RelayMsg::PopChallenge::nonce`].
	pub nonce: [u8; 16],
	/// [`pop_proof`] over the X25519 secret shared with the challenge's `relay_pk`.
	pub mac: [u8; 32],
}

/// Messages sent **client → relay**.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
	/// Join the relay; the relay replies with [`RelayMsg::Registered`] (assigns id + token).
	///
	/// `auth` is `None` on the first attempt. If the relay has an auth policy it answers
	/// with [`RelayMsg::AuthRequired`] (carrying a challenge nonce); the client then
	/// re-sends `Register` with `auth: Some(_)` built from that nonce. A relay with no
	/// auth policy ignores `auth` entirely. v4 wire addition (see [`PROTOCOL_VERSION`]).
	Register {
		version: u16,
		pubkey: PublicKey,
		name: Option<String>,
		auth: Option<AuthProof>,
	},
	/// Keep the registration (and the observed public address) alive.
	Heartbeat { id: DeviceId, token: Token },
	/// Requester asks the relay to reach `target`. `hello` carries the requester's
	/// ephemeral handshake (opaque to the relay).
	Connect {
		id: DeviceId,
		token: Token,
		target: DeviceId,
		session: SessionId,
		hello: Vec<u8>,
	},
	/// Target accepts an incoming connection; `answer` carries its handshake reply.
	Accept {
		id: DeviceId,
		token: Token,
		session: SessionId,
		answer: Vec<u8>,
	},
	/// Tunnel an (already-encrypted) payload through the relay because P2P failed.
	RelayData {
		id: DeviceId,
		token: Token,
		session: SessionId,
		payload: Vec<u8>,
	},
	/// Gracefully leave.
	Bye { id: DeviceId, token: Token },
}

/// Messages sent **relay → client**.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RelayMsg {
	Registered {
		id: DeviceId,
		token: Token,
		/// The relay's advertised end-to-end-encryption policy: `true` when the operator
		/// runs the relay in E2E-required mode. Pulsar sessions are ALWAYS end-to-end
		/// encrypted (the relay only ever forwards sealed blobs), so a compliant client
		/// already satisfies this; the flag lets the client refuse any downgrade and lets
		/// the UI show a "relay forces E2E" indicator. `false` on a relay with no policy.
		/// v4 wire addition (see [`PROTOCOL_VERSION`]).
		e2e_required: bool,
		/// A durable **access key** the client stores and presents in every later
		/// [`AuthProof::key`], so the user is asked for their password/2FA only on the
		/// FIRST connection from this device. Issued only when the device just satisfied
		/// an interactive factor on an authenticated relay; `None` on an open relay and
		/// `None` when this registration already authenticated with a key (the client
		/// keeps the one it has). The key is bound to the device's public key and to the
		/// relay's current credentials, so it stops working the moment the operator
		/// changes them — and only for that device if the key leaks.
		/// v5 wire addition (see [`PROTOCOL_VERSION`]).
		auth_key: Option<String>,
	},
	HeartbeatAck,
	/// Delivered to the **target**: someone wants to connect. Includes the
	/// requester's public address so the target can start hole-punching.
	Incoming {
		from: DeviceId,
		from_addr: SocketAddr,
		session: SessionId,
		hello: Vec<u8>,
	},
	/// Delivered to the **requester**: the target was found and accepted; includes
	/// the target's public address + handshake answer.
	PeerFound {
		target: DeviceId,
		target_addr: SocketAddr,
		session: SessionId,
		answer: Vec<u8>,
		/// The relay's PER-SESSION forwarding rate cap in **kbit/s** (`0` = unlimited /
		/// not configured). When non-zero, the requester clamps its stream's target
		/// bitrate to (a headroom-discounted) cap so a relayed session starts within the
		/// pipe instead of overshooting and waiting for the loss-driven ABR to ramp down.
		/// Only the relay-fallback path carries a meaningful value; a direct/P2P session
		/// is uncapped (`0`). v3 wire addition (see [`PROTOCOL_VERSION`]).
		rate_cap_kbps: u32,
	},
	/// A payload tunnelled from the peer (relay-fallback path).
	RelayData {
		session: SessionId,
		payload: Vec<u8>,
	},
	Error {
		code: ErrCode,
		message: String,
	},
	/// The relay has an auth policy and this registration is missing (or carries a
	/// stale) credential. Tells the client which factors are needed and hands it a fresh
	/// challenge `nonce` to build the [`AuthProof`] with. The client prompts the user as
	/// needed, then re-sends [`ClientMsg::Register`] with `auth: Some(_)`. Appended last
	/// (index 6) so earlier variant indices stay stable; only v4 clients (the only ones a
	/// v4 relay challenges) need to decode it. v4 wire addition (see [`PROTOCOL_VERSION`]).
	AuthRequired {
		/// The relay requires a password factor.
		password: bool,
		/// The relay requires a TOTP (2FA) factor.
		totp: bool,
		/// Per-attempt challenge nonce to fold into the password proof (and echo back).
		nonce: [u8; 16],
	},
	/// Asks a client that sent a [`RegisterExt`] to prove it holds its private key: it
	/// answers by re-sending `Register` with [`RegisterExt::pop`] built by [`pop_proof`]
	/// from `X25519(own secret, relay_pk)`. Appended last (index 7); only sent to clients
	/// that advertised the extension, so older clients never see it.
	PopChallenge {
		nonce: [u8; 16],
		/// A one-off relay X25519 public key for this challenge.
		relay_pk: [u8; 32],
	},
}

/// Messages sent **peer ↔ peer** directly (after hole punching), or wrapped in
/// `RelayData` when relayed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PeerMsg {
	/// Hole-punch probe.
	Punch {
		session: SessionId,
		seq: u32,
	},
	/// Hole-punch reply — receiving one confirms the direct path works.
	PunchAck {
		session: SessionId,
		seq: u32,
	},
	/// Encrypted media/control payload.
	Data {
		session: SessionId,
		seq: u64,
		// Bulk bytes, not a per-element sequence; the bincode wire format is unchanged
		// (`data_payload_wire_format_is_unchanged`).
		#[serde(with = "serde_bytes")]
		payload: Vec<u8>,
	},
	KeepAlive {
		session: SessionId,
	},
	/// Direct-IP handshake (relay-less): initiator announces its X25519 public key
	/// plus a fresh per-session salt (mixed into the data key so reconnects don't
	/// reuse a key).
	Hello {
		session: SessionId,
		pubkey: PublicKey,
		salt: [u8; 32],
	},
	/// Direct-IP handshake reply: responder returns its public key + its own fresh
	/// salt so both sides derive the same per-session key, then hole-punch as usual.
	HelloAck {
		session: SessionId,
		pubkey: PublicKey,
		salt: [u8; 32],
	},
	/// Direct-IP handshake with **forward secrecy**: like [`PeerMsg::Hello`] plus a fresh
	/// per-session ephemeral X25519 public key (`eph`) and a capability bitfield (`caps`,
	/// see [`CAP_PAKE`]). Appended after the v1 variants, so it is wire-additive: an old
	/// peer fails to decode it and ignores the datagram, so initiators also send the
	/// legacy `Hello` for old responders.
	Hello2 {
		session: SessionId,
		pubkey: PublicKey,
		salt: [u8; 32],
		eph: PublicKey,
		caps: u8,
	},
	/// Reply to [`PeerMsg::Hello2`] — the responder's static key, salt, ephemeral key, caps.
	HelloAck2 {
		session: SessionId,
		pubkey: PublicKey,
		salt: [u8; 32],
		eph: PublicKey,
		caps: u8,
	},
}

/// Handshake capability bit: the peer speaks the PAKE session-auth handshake (the
/// one-time / connect password never travels, not even inside the encrypted session).
/// Carried in [`PeerMsg::Hello2`]/[`PeerMsg::HelloAck2`] and in the relay-path handshake
/// blob extension (see pulsar-core `connection`).
pub const CAP_PAKE: u8 = 0b0000_0001;

/// Handshake capability bit: the peer can answer a host's two-factor (TOTP) challenge
/// after the password step (pulsar-core `Msg::NeedTotp` / `Msg::Totp`). A host with 2FA
/// enabled refuses a client without it instead of leaving it waiting on a message it
/// cannot read.
pub const CAP_TOTP: u8 = 0b0000_0010;

/// The password factor of an [`AuthProof`]: `SHA-256(nonce || password)`.
///
/// Defined once here so the client (building the proof) and the relay (verifying it)
/// derive byte-identical values. The raw password is never placed on the wire; only this
/// digest is, bound to the relay's per-attempt `nonce` so a passive observer can neither
/// recover the password nor reuse the proof under a fresh nonce.
pub fn password_proof(nonce: &[u8; 16], password: &str) -> [u8; 32] {
	use sha2::{Digest, Sha256};
	let mut h = Sha256::new();
	h.update(nonce);
	h.update(password.as_bytes());
	h.finalize().into()
}

/// The MAC of a [`PopProof`]: `SHA-256(label || shared || nonce || client_pk || relay_pk)`,
/// where `shared = X25519(client secret, relay_pk) = X25519(relay secret, client_pk)`. Only
/// the holder of the client's private key (or of the relay's one-off key) can compute it.
/// All inputs are fixed-length, so the plain hash is an unambiguous MAC here.
pub fn pop_proof(
	shared: &[u8; 32],
	nonce: &[u8; 16],
	client_pk: &PublicKey,
	relay_pk: &[u8; 32],
) -> [u8; 32] {
	use sha2::{Digest, Sha256};
	let mut h = Sha256::new();
	h.update(b"pulsar-relay-pop-v1");
	h.update(shared);
	h.update(nonce);
	h.update(client_pk);
	h.update(relay_pk);
	h.finalize().into()
}

/// Encode a `Register` with its [`RegisterExt`] appended (one datagram).
pub fn encode_register(msg: &ClientMsg, ext: &RegisterExt) -> Vec<u8> {
	let mut out = encode(msg);
	out.extend_from_slice(&encode(ext));
	out
}

/// Decode a client datagram, returning the [`RegisterExt`] a `Register` carries (if any).
/// A missing or malformed extension yields `None`: the client is treated as one that
/// predates it.
pub fn decode_client(buf: &[u8]) -> Result<(ClientMsg, Option<RegisterExt>), bincode::Error> {
	let msg: ClientMsg = decode(buf)?;
	let ext = match msg {
		// The extension follows the message, whose encoded length is its serialized size.
		ClientMsg::Register { .. } => {
			let used = bincode::serialized_size(&msg)? as usize;
			buf.get(used..)
				.filter(|rest| !rest.is_empty())
				.and_then(|rest| decode(rest).ok())
		}
		_ => None,
	};
	Ok((msg, ext))
}

/// What a relay says about a session, appended to the datagram of a `PeerFound` or an `Incoming`,
/// so that both ends hear it.
///
/// Clients that predate it ignore the trailing bytes ([`decode`] always has), and a relay that
/// predates it sends none, so this needs no new [`PROTOCOL_VERSION`]. New fields go to the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExt {
	/// The relay drops everything of the session once it has forwarded this many bytes, both
	/// directions together: the lengths of the `RelayData` payloads. 0 = no limit.
	pub total_bytes: u64,
}

/// Encode a `PeerFound` or `Incoming` with its [`SessionExt`] appended (one datagram). An extension
/// that says nothing is left out.
pub fn encode_session(msg: &RelayMsg, ext: &SessionExt) -> Vec<u8> {
	let mut out = encode(msg);
	if *ext != SessionExt::default() {
		out.extend_from_slice(&encode(ext));
	}
	out
}

/// Decode a relay datagram, returning the [`SessionExt`] a `PeerFound` or `Incoming` carries (if
/// any). A missing or malformed one yields `None`, as from a relay that predates it.
pub fn decode_relay(buf: &[u8]) -> Result<(RelayMsg, Option<SessionExt>), bincode::Error> {
	let msg: RelayMsg = decode(buf)?;
	let ext = match msg {
		RelayMsg::PeerFound { .. } | RelayMsg::Incoming { .. } => {
			let used = bincode::serialized_size(&msg)? as usize;
			buf.get(used..)
				.filter(|rest| !rest.is_empty())
				.and_then(|rest| decode(rest).ok())
		}
		_ => None,
	};
	Ok((msg, ext))
}

/// Encode any protocol message to bytes (one datagram).
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
	bincode::serialize(msg).expect("protocol messages are always serializable")
}

/// Decode a protocol message from bytes.
pub fn decode<T: for<'de> Deserialize<'de>>(buf: &[u8]) -> Result<T, bincode::Error> {
	bincode::deserialize(buf)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `serde_bytes` on `PeerMsg::Data.payload` must not change a single byte on the wire, or
	/// peers on different versions would stop understanding each other.
	#[test]
	fn data_payload_wire_format_is_unchanged() {
		#[derive(Serialize, Deserialize, PartialEq, Debug)]
		enum Old {
			_V0,
			Data {
				session: SessionId,
				seq: u64,
				payload: Vec<u8>,
			},
		}
		let payload: Vec<u8> = (0..=255u8).cycle().take(1500).collect();
		let session: SessionId = Default::default();
		let new = encode(&PeerMsg::Data {
			session,
			seq: 42,
			payload: payload.clone(),
		});
		// Same variant index as in PeerMsg, so the encodings are directly comparable.
		let idx = u32::from_le_bytes(new[0..4].try_into().unwrap());
		let mut old = encode(&Old::Data {
			session,
			seq: 42,
			payload: payload.clone(),
		});
		old[0..4].copy_from_slice(&idx.to_le_bytes());
		assert_eq!(new, old);
		match decode::<PeerMsg>(&old).unwrap() {
			PeerMsg::Data {
				seq, payload: p, ..
			} => {
				assert_eq!(seq, 42);
				assert_eq!(p, payload);
			}
			other => panic!("decoded {other:?}"),
		}
	}

	fn hex(b: &[u8]) -> String {
		b.iter().map(|x| format!("{x:02x}")).collect()
	}

	/// Known-answer test: `password_proof` is on the wire (client builds, relay verifies),
	/// so its bytes must never drift across a sha2 upgrade. Expected values computed
	/// independently (Python `hashlib.sha256(nonce + password)`).
	#[test]
	fn password_proof_known_answer() {
		let nonce: [u8; 16] = std::array::from_fn(|i| i as u8);
		assert_eq!(
			hex(&password_proof(&nonce, "correct horse ✓")),
			"e2633b79d3c273c042733849cb7c690ad59938e7defce5597c33028e08951dd7"
		);
		assert_eq!(
			hex(&password_proof(&[0xff; 16], "")),
			"5ac6a5945f16500911219129984ba8b387a06f24fe383ce4e81a73294065461b"
		);
	}

	#[test]
	fn device_id_groups_and_parses_round_trip() {
		let id = DeviceId::new(482_913_056).unwrap();
		assert_eq!(id.grouped(), "482 913 056");
		assert_eq!(DeviceId::parse("482 913 056"), Some(id));
		assert_eq!(DeviceId::parse("482913056"), Some(id));
		assert_eq!(DeviceId::parse("ID 482-913-056!"), Some(id));
	}

	#[test]
	fn grouped_survives_out_of_range_wire_ids() {
		// Deserialize doesn't validate the range, so a crafted datagram can produce
		// e.g. DeviceId(5) — grouped()/Debug must fall back, not panic on slicing.
		assert_eq!(DeviceId(5).grouped(), "5");
		assert_eq!(DeviceId(1_000_000_000).grouped(), "1000000000");
		assert_eq!(format!("{:?}", DeviceId(5)), "DeviceId(5)");
	}

	#[test]
	fn device_id_rejects_out_of_range() {
		assert_eq!(DeviceId::new(99_999_999), None); // 8 digits
		assert_eq!(DeviceId::new(1_000_000_000), None); // 10 digits
		assert!(DeviceId::new(DeviceId::MIN).is_some());
		assert!(DeviceId::new(DeviceId::MAX).is_some());
	}

	#[test]
	fn random_device_id_is_always_nine_digits() {
		let mut rng = rand::rng();
		for _ in 0..1000 {
			let id = DeviceId::random(&mut rng);
			assert_eq!(id.0.to_string().len(), 9);
			assert!(DeviceId::new(id.0).is_some());
		}
	}

	#[test]
	fn token_is_random_and_hex_is_32_chars() {
		let mut rng = rand::rng();
		let a = Token::random(&mut rng);
		let b = Token::random(&mut rng);
		assert_ne!(a.0, b.0, "two random tokens collided");
		assert_eq!(a.to_hex().len(), 32);
	}

	#[test]
	fn client_messages_round_trip() {
		let mut rng = rand::rng();
		let id = DeviceId::random(&mut rng);
		let token = Token::random(&mut rng);
		let msgs = vec![
			ClientMsg::Register {
				version: PROTOCOL_VERSION,
				pubkey: [7u8; 32],
				name: Some("Ev PC’si".into()),
				auth: None,
			},
			ClientMsg::Register {
				version: PROTOCOL_VERSION,
				pubkey: [7u8; 32],
				name: Some("Ev PC’si".into()),
				auth: Some(AuthProof {
					nonce: [9u8; 16],
					password: Some([4u8; 32]),
					totp: Some("123456".into()),
					key: None,
				}),
			},
			ClientMsg::Register {
				version: PROTOCOL_VERSION,
				pubkey: [7u8; 32],
				name: None,
				// A returning device: the stored access key alone, no interactive factors.
				auth: Some(AuthProof {
					nonce: [0u8; 16],
					password: None,
					totp: None,
					key: Some("0000000000000000deadbeef".into()),
				}),
			},
			ClientMsg::Heartbeat { id, token },
			ClientMsg::Connect {
				id,
				token,
				target: DeviceId::new(719_204_663).unwrap(),
				session: 42,
				hello: vec![1, 2, 3],
			},
			ClientMsg::RelayData {
				id,
				token,
				session: 42,
				payload: vec![9; 200],
			},
			ClientMsg::Bye { id, token },
		];
		for m in msgs {
			let bytes = encode(&m);
			let back: ClientMsg = decode(&bytes).unwrap();
			assert_eq!(m, back);
		}
	}

	#[test]
	fn relay_messages_round_trip() {
		let id = DeviceId::new(305_881_027).unwrap();
		let addr: SocketAddr = "203.0.113.5:51820".parse().unwrap();
		let msgs = vec![
			RelayMsg::Registered {
				id,
				token: Token([3u8; 16]),
				e2e_required: false,
				auth_key: None,
			},
			RelayMsg::Registered {
				id,
				token: Token([3u8; 16]),
				e2e_required: true,
				auth_key: Some("issued-access-key".into()),
			},
			RelayMsg::AuthRequired {
				password: true,
				totp: true,
				nonce: [5u8; 16],
			},
			RelayMsg::HeartbeatAck,
			RelayMsg::Incoming {
				from: id,
				from_addr: addr,
				session: 7,
				hello: vec![4, 5],
			},
			RelayMsg::PeerFound {
				target: id,
				target_addr: addr,
				session: 7,
				answer: vec![6, 7],
				rate_cap_kbps: 10_000,
			},
			RelayMsg::Error {
				code: ErrCode::TargetOffline,
				message: "offline".into(),
			},
		];
		for m in msgs {
			assert_eq!(decode::<RelayMsg>(&encode(&m)).unwrap(), m);
		}
	}

	/// Wire-compat regression: a relay that rejects an old-protocol client MUST send a
	/// `RelayMsg::Error` whose `ErrCode` variant is decodable by the old client.
	///
	/// Before this fix the relay sent `ErrCode::IncompatibleVersion` (variant index 5).
	/// Old clients only know indices 0..=4; bincode returns a hard error on index 5 and
	/// `handle_datagram` silently drops the datagram — the "update required" path is
	/// never reached, and the client hangs until `REGISTER_TIMEOUT`.
	///
	/// The correct reply uses `ErrCode::Protocol` (variant index 3), which every build
	/// can decode. We prove this here by encoding with a 6-variant enum (the current
	/// `ErrCode`) and decoding with a 5-variant mirror (simulating an old client).
	#[test]
	fn version_mismatch_error_decodable_by_old_client() {
		// Encode a `RelayMsg::Error { code: Protocol, message: "incompatible protocol version" }`
		// using the current (6-variant) ErrCode — this is exactly what the relay now sends.
		let wire = encode(&RelayMsg::Error {
			code: ErrCode::Protocol,
			message: "incompatible protocol version".into(),
		});

		// A 5-variant mirror of ErrCode that matches what pre-IncompatibleVersion builds
		// compiled against. Bincode decodes by variant index, so the indices 0..=4 map
		// identically — `Protocol` is index 3 in both the old 5-variant and the new
		// 6-variant enum, and must decode without error.
		#[derive(Debug, PartialEq, serde::Deserialize)]
		enum OldErrCode {
			TargetOffline,
			BadToken,
			NotRegistered,
			Protocol,
			RelayFull,
		}
		#[derive(Debug, PartialEq, serde::Deserialize)]
		enum OldRelayMsg {
			Registered {
				id: DeviceId,
				token: Token,
			},
			HeartbeatAck,
			Incoming {
				from: DeviceId,
				from_addr: std::net::SocketAddr,
				session: SessionId,
				hello: Vec<u8>,
			},
			PeerFound {
				target: DeviceId,
				target_addr: std::net::SocketAddr,
				session: SessionId,
				answer: Vec<u8>,
			},
			RelayData {
				session: SessionId,
				payload: Vec<u8>,
			},
			Error {
				code: OldErrCode,
				message: String,
			},
		}

		let decoded = decode::<OldRelayMsg>(&wire)
			.expect("old-client ErrCode (5 variants) must decode Protocol (index 3) without error");
		assert!(
			matches!(
				decoded,
				OldRelayMsg::Error {
					code: OldErrCode::Protocol,
					..
				}
			),
			"expected Protocol error, got {decoded:?}"
		);

		// Confirm the PREVIOUS (buggy) behaviour: IncompatibleVersion (index 5) is
		// undecodable by a 5-variant enum — this would have been what the old client saw.
		let buggy_wire = encode(&RelayMsg::Error {
			code: ErrCode::IncompatibleVersion,
			message: "incompatible protocol version".into(),
		});
		assert!(
			decode::<OldRelayMsg>(&buggy_wire).is_err(),
			"ErrCode index 5 must be an error for a 5-variant enum (proves the pre-fix bug)"
		);
	}

	#[test]
	fn peer_messages_round_trip() {
		let msgs = vec![
			PeerMsg::Punch { session: 1, seq: 0 },
			PeerMsg::PunchAck { session: 1, seq: 0 },
			PeerMsg::Data {
				session: 1,
				seq: 99,
				payload: vec![0xAB; 512],
			},
			PeerMsg::KeepAlive { session: 1 },
			PeerMsg::Hello {
				session: 1,
				pubkey: [9u8; 32],
				salt: [3u8; 32],
			},
			PeerMsg::HelloAck {
				session: 1,
				pubkey: [8u8; 32],
				salt: [4u8; 32],
			},
			PeerMsg::Hello2 {
				session: 1,
				pubkey: [9u8; 32],
				salt: [3u8; 32],
				eph: [7u8; 32],
				caps: CAP_PAKE,
			},
			PeerMsg::HelloAck2 {
				session: 1,
				pubkey: [8u8; 32],
				salt: [4u8; 32],
				eph: [6u8; 32],
				caps: CAP_PAKE,
			},
		];
		for m in msgs {
			assert_eq!(decode::<PeerMsg>(&encode(&m)).unwrap(), m);
		}
	}

	/// `Hello2`/`HelloAck2` are appended AFTER the v1 variants, so the existing variant
	/// indices (what an old peer decodes) are unchanged — the change is wire-additive.
	#[test]
	fn hello2_is_wire_additive() {
		#[derive(Debug, PartialEq, Serialize, Deserialize)]
		enum OldPeerMsg {
			Punch {
				session: SessionId,
				seq: u32,
			},
			PunchAck {
				session: SessionId,
				seq: u32,
			},
			Data {
				session: SessionId,
				seq: u64,
				payload: Vec<u8>,
			},
			KeepAlive {
				session: SessionId,
			},
			Hello {
				session: SessionId,
				pubkey: PublicKey,
				salt: [u8; 32],
			},
			HelloAck {
				session: SessionId,
				pubkey: PublicKey,
				salt: [u8; 32],
			},
		}
		let legacy = encode(&PeerMsg::Hello {
			session: 5,
			pubkey: [1u8; 32],
			salt: [2u8; 32],
		});
		assert_eq!(
			decode::<OldPeerMsg>(&legacy).unwrap(),
			OldPeerMsg::Hello {
				session: 5,
				pubkey: [1u8; 32],
				salt: [2u8; 32]
			}
		);
		let v2 = encode(&PeerMsg::Hello2 {
			session: 5,
			pubkey: [1u8; 32],
			salt: [2u8; 32],
			eph: [3u8; 32],
			caps: CAP_PAKE,
		});
		assert!(
			decode::<OldPeerMsg>(&v2).is_err(),
			"old peers must ignore Hello2"
		);
	}

	/// A relay that predates [`RegisterExt`] decodes a `Register` with the extension appended
	/// (bincode ignores trailing bytes), and a new relay reads both forms.
	#[test]
	fn register_ext_is_wire_additive() {
		let reg = ClientMsg::Register {
			version: PROTOCOL_VERSION,
			pubkey: [3; 32],
			name: Some("pc".into()),
			auth: None,
		};
		let ext = RegisterExt {
			pop: Some(PopProof {
				nonce: [1; 16],
				mac: [2; 32],
			}),
		};
		let wire = encode_register(&reg, &ext);
		assert_eq!(decode::<ClientMsg>(&wire).unwrap(), reg, "old relay view");
		assert_eq!(decode_client(&wire).unwrap(), (reg.clone(), Some(ext)));
		assert_eq!(decode_client(&encode(&reg)).unwrap(), (reg.clone(), None));
		let capable = encode_register(&reg, &RegisterExt::default());
		assert_eq!(
			decode_client(&capable).unwrap().1,
			Some(RegisterExt { pop: None })
		);
		// Non-Register messages never carry one.
		let hb = ClientMsg::Heartbeat {
			id: DeviceId(123_456_789),
			token: Token([0; 16]),
		};
		assert_eq!(decode_client(&encode(&hb)).unwrap(), (hb, None));
	}

	/// New variants are appended, so existing indices stay stable on the wire.
	#[test]
	fn pop_variants_are_appended() {
		let c = encode(&RelayMsg::PopChallenge {
			nonce: [0; 16],
			relay_pk: [0; 32],
		});
		assert_eq!(&c[..4], &7u32.to_le_bytes());
		assert_eq!(&encode(&ErrCode::BadProof)[..4], &7u32.to_le_bytes());
	}

	#[test]
	fn pop_proof_binds_every_input() {
		let base = pop_proof(&[1; 32], &[2; 16], &[3; 32], &[4; 32]);
		assert_ne!(base, pop_proof(&[9; 32], &[2; 16], &[3; 32], &[4; 32]));
		assert_ne!(base, pop_proof(&[1; 32], &[9; 16], &[3; 32], &[4; 32]));
		assert_ne!(base, pop_proof(&[1; 32], &[2; 16], &[9; 32], &[4; 32]));
		assert_ne!(base, pop_proof(&[1; 32], &[2; 16], &[3; 32], &[9; 32]));
	}

	#[test]
	fn a_sessions_limit_is_additive() {
		let id = DeviceId::new(123_456_789).unwrap();
		let addr: SocketAddr = "203.0.113.7:5000".parse().unwrap();
		let ext = SessionExt {
			total_bytes: 20_000_000_000,
		};
		for m in [
			RelayMsg::Incoming {
				from: id,
				from_addr: addr,
				session: 7,
				hello: vec![4, 5],
			},
			RelayMsg::PeerFound {
				target: id,
				target_addr: addr,
				session: 7,
				answer: vec![6, 7],
				rate_cap_kbps: 20_000,
			},
		] {
			let wire = encode_session(&m, &ext);
			// Exactly this, as clients read it by hand, too.
			assert_eq!(
				wire,
				[encode(&m), 20_000_000_000u64.to_le_bytes().to_vec()].concat()
			);
			// An older client.
			assert_eq!(decode::<RelayMsg>(&wire).unwrap(), m);
			assert_eq!(decode_relay(&wire).unwrap(), (m.clone(), Some(ext)));
			// An older relay, one without a limit, and a later one with more to say.
			assert_eq!(decode_relay(&encode(&m)).unwrap(), (m.clone(), None));
			assert_eq!(encode_session(&m, &SessionExt::default()), encode(&m));
			assert_eq!(decode_relay(&wire[..wire.len() - 1]).unwrap().1, None);
			let more = [&wire[..], &[1, 2, 3]].concat();
			assert_eq!(decode_relay(&more).unwrap().1, Some(ext));
		}
		let other = [encode(&RelayMsg::HeartbeatAck), vec![9; 8]].concat();
		assert_eq!(
			decode_relay(&other).unwrap(),
			(RelayMsg::HeartbeatAck, None)
		);
	}
}
