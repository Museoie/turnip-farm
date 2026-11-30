# Integration note — Rust R2 client + TKP1 codec (PR 2, R2/S3 workstream)

Self-contained Rust modules ported from the Bun source. They live under
`src/server-rust/src/r2/` and `src/server-rust/src/ingest/` and take plain
constructor params — no server config, DB, or HTTP types. The coordinator
merges them into the Rust server built by the foundation builder.

## Files created

```
src/server-rust/Cargo.toml            # STANDALONE CHECK MANIFEST — delete on merge (see below)
src/server-rust/Cargo.lock            # exact versions tested — keep as reference, regenerate at root
src/server-rust/src/lib.rs            # wires `r2` + `ingest` for the standalone check
src/server-rust/src/main.rs           # STUB binary — delete on merge; foundation owns main.rs
src/server-rust/src/r2/mod.rs         # R2Config + re-exports
src/server-rust/src/r2/sigv4.rs       # shared SigV4 primitives (HMAC chain, amz dates,
                                      # encodeURIComponent, canonical-query helpers)
src/server-rust/src/r2/presign.rs     # presign_url / presign_put / presign_get (presign.ts)
src/server-rust/src/r2/keys.rs        # staging_key_for / canonical_key_for (keys.ts)
src/server-rust/src/r2/error.rs       # R2Error, BlobTooLargeError
src/server-rust/src/r2/transport.rs   # HttpTransport trait + ReqwestTransport + HttpRequest/Response
src/server-rust/src/r2/client.rs      # R2Client: presign_put/get, get_stream, delete_object (client.ts)
src/server-rust/src/ingest/mod.rs     # re-exports
src/server-rust/src/ingest/store.rs   # R2BlobStore + sign_request + parse_list_xml (store.ts)
src/server-rust/src/ingest/tkp1_codec.rs  # decode/encode, gap rule (tkp1-codec.ts)
src/server-rust/src/ingest/tkp1.rs    # resampler, canonical gzip, gunzip_capped,
                                      # canonicalize_staged (tkp1.ts)
src/server-rust/tests/fixtures/       # Bun-generated fixtures for the byte-exact tests
  canon-small.bin  plain-small.bin  staged-small.gz    # POSE_FORMAT §11.1, 3 frames @10 Hz
  canon-big10.bin  plain-big10.bin  staged-big10.gz    # 1000 frames @10 Hz (4 deflate blocks)
  canon-big30.bin  plain-big30.bin  staged-big30.gz    # 1000 frames @30 Hz → 334 canonical
```

No Bun source, conformance test, or other directory was touched.

## Dependency lines to merge into the root Cargo.toml

Versions mirror `~/workspace/budget/src/server-rust/Cargo.toml` at
`origin/main 1ac49c57` wherever the crates overlap (`*` below):

```toml
[dependencies]
base64 = "0.23.1"          # *
bytes = "1.12.2"           # *
chrono = "0.4.45"          # *
flate2 = { version = "1.1", default-features = false, features = ["zlib-ng"] }
futures = "0.3.34"         # *
hex = "0.4.3"              # *
hmac = "0.12.1"
regex = "1.13.2"           # *
reqwest = { version = "0.13.5", default-features = false, features = ["rustls", "json", "system-proxy", "query", "form", "stream"] }  # * + "stream"
sha2 = "0.10.9"            # *
tokio = { version = "1.53.3", features = ["full"] }  # *
```

Two lines need care:

- **`flate2` with the `zlib-ng` backend is load-bearing, not a preference.**
  The canonical gzip must be byte-identical to Bun's `deflateRawSync`
  output. `miniz_oxide` and stock zlib both produce different bytes;
  `zlib-ng` at the default level 6 matches byte-for-byte on all three
  fixtures (verified empirically, see below). Do not switch backends.
  The byte-exact unit tests fail first if a future zlib-ng version
  drifts; the conformance suite itself only requires framing
  properties + decoded-content equality.
- **`reqwest` needs the extra `"stream"` feature** (for `bytes_stream`,
  used by the capped body streams). Everything else matches budget.

No `serde`/`anyhow` needed: errors are a custom `R2Error` enum,
LIST XML is parsed with `regex` exactly like the Bun code.

On merge: delete `src/server-rust/Cargo.toml` and
`src/server-rust/src/main.rs` (stub). Keep `src/lib.rs` only if the
foundation's crate layout wants a lib target; otherwise delete it too
and wire `mod r2; mod ingest;` from the real `main.rs`/`lib.rs`.

## Public API

```rust
// r2/mod.rs
pub struct R2Config { pub account_id: String, pub access_key_id: String,
                      pub secret_access_key: String, pub bucket: String }
impl R2Config { pub fn new(account_id, access_key_id, secret_access_key, bucket) -> Self }

// r2/presign.rs
pub const PRESIGN_TTL_SEC: u64 = 900;
pub struct PresignedUrl { pub url: String, pub expires_at: DateTime<Utc> }
pub enum PresignMethod { Get, Put, Delete }
pub fn r2_host(cfg: &R2Config) -> String;   // <bucket>.<account>.r2.cloudflarestorage.com
pub fn presign_url(cfg: &R2Config, method: PresignMethod, key: &str,
                   expires_in_sec: u64, now: DateTime<Utc>) -> PresignedUrl;
pub fn presign_put(cfg: &R2Config, key: &str, now: DateTime<Utc>) -> PresignedUrl; // 900s
pub fn presign_get(cfg: &R2Config, key: &str, now: DateTime<Utc>) -> PresignedUrl; // 900s

// r2/keys.rs
pub const STAGING_PREFIX: &str = "staging/";
pub fn staging_key_for(source_id: &str) -> String;    // staging/<id>.tkp1.gz
pub fn canonical_key_for(source_id: &str) -> String;  // poses/<id>.tkp1.gz

// r2/transport.rs
pub struct HttpRequest { pub method: String, pub url: String,
                         pub headers: Vec<(String, String)>, pub body: Option<Vec<u8>> }
pub struct HttpResponse { pub status: u16, pub headers: Vec<(String, String)>,
                          pub body: BodyStream }       // chunked stream
impl HttpResponse { pub fn header(&self, name: &str) -> Option<&str>;
                    pub fn is_success(&self) -> bool;
                    pub async fn bytes(self) -> Result<Vec<u8>, R2Error>;
                    pub async fn text(self) -> Result<String, R2Error>; }
pub trait HttpTransport: Send + Sync {
    fn send(&self, req: HttpRequest)
        -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>>;
}
pub struct ReqwestTransport; // wraps a reqwest::Client (rustls + system-proxy)
impl ReqwestTransport { pub fn new(client: reqwest::Client) -> Self;
                        pub fn default_client() -> reqwest::Client; }

// r2/client.rs
pub const MAX_CANONICAL_BLOB_BYTES: u64 = 64 * 1024 * 1024;
pub struct R2Client;
impl R2Client {
    pub fn new(cfg: R2Config) -> Self;                                   // default reqwest transport
    pub fn with_transport(cfg: R2Config, transport: Arc<dyn HttpTransport>) -> Self;
    pub fn with_http_client(cfg: R2Config, client: reqwest::Client) -> Self; // e.g. extra-CA client
    pub fn with_clock(self, now: fn() -> DateTime<Utc>) -> Self;         // tests
    pub fn presign_put(&self, key: &str) -> PresignedUrl;
    pub fn presign_get(&self, key: &str) -> PresignedUrl;
    pub async fn get_stream(&self, key: &str, max_bytes: Option<u64>)
        -> Result<Option<CappedStream>, R2Error>;   // None on 404; 60s presigned GET
    pub async fn delete_object(&self, key: &str) -> Result<(), R2Error>; // 404 is a no-op; 60s presigned DELETE
}
pub struct CappedStream; // impl Stream<Item = Result<Bytes, R2Error>>; errors BlobTooLarge past the cap
impl CappedStream { pub async fn collect_bytes(self) -> Result<Vec<u8>, R2Error>; }
pub fn check_declared_length(content_length: Option<&str>, key: &str, max_bytes: u64) -> Result<(), R2Error>;

// r2/error.rs
pub struct BlobTooLargeError { pub key: String, pub max_bytes: u64 } // "R2 GET <key>: blob exceeds <n> bytes"
pub enum R2Error { BlobTooLarge(BlobTooLargeError),
                   GetFailed { key: String, status: u16 },      // "R2 GET <key> failed: <status>"
                   DeleteFailed { key: String, status: u16 },   // "R2 DELETE <key> failed: <status>"
                   StoreFailed { status: u16, operation: &'static str, message: String },
                   Transport(String) }

// ingest/store.rs
pub struct BlobUpload { pub body: Vec<u8>, pub sha256: [u8; 32] }
impl BlobUpload { pub fn new(body: Vec<u8>) -> Self;   // computes sha256
                  pub fn with_sha256(body: Vec<u8>, sha256: [u8; 32]) -> Self; }
pub struct StoredObject { pub body: CappedStream, pub checksum_sha256: Option<String> }
pub struct ListPage { pub keys: Vec<String>, pub next_continuation_token: Option<String> }
pub struct SignedRequest { pub url: String, pub headers: Vec<(String, String)> }
pub fn sign_request(cfg: &R2Config, method: &str, key: Option<&str>,
                    query: &[(&str, &str)], extra_headers: &[(&str, &str)],
                    payload_hash: &str, now: DateTime<Utc>) -> SignedRequest;
pub fn parse_list_xml(xml: &str) -> ListPage;   // same regexes as the Bun code
pub trait BlobStore: Send + Sync {               // the worker depends on this, as in Bun
    fn get<'a>(&'a self, key: &'a str) -> Pin<Box<dyn Future<Output = Result<Option<StoredObject>, R2Error>> + Send + 'a>>;
    fn put<'a>(&'a self, key: &'a str, upload: BlobUpload, content_type: &'a str) -> Pin<Box<dyn Future<Output = Result<(), R2Error>> + Send + 'a>>;
    fn delete<'a>(&'a self, key: &'a str) -> Pin<Box<dyn Future<Output = Result<(), R2Error>> + Send + 'a>>;
    fn list_page<'a>(&'a self, prefix: &'a str, continuation_token: Option<&'a str>) -> Pin<Box<dyn Future<Output = Result<ListPage, R2Error>> + Send + 'a>>;
}
pub struct R2BlobStore;
impl R2BlobStore {
    pub fn new(cfg: R2Config) -> Self;
    pub fn with_transport(cfg: R2Config, transport: Arc<dyn HttpTransport>) -> Self;
    pub fn with_http_client(cfg: R2Config, client: reqwest::Client) -> Self;
    pub fn with_clock_and_max_bytes(self, now: fn() -> DateTime<Utc>, max_bytes: u64) -> Self;
    pub async fn get(&self, key: &str) -> Result<Option<StoredObject>, R2Error>;
    pub async fn put(&self, key: &str, upload: BlobUpload, content_type: &str) -> Result<(), R2Error>;
    pub async fn delete(&self, key: &str) -> Result<(), R2Error>;   // 404 is a no-op
    pub async fn list_page(&self, prefix: &str, continuation_token: Option<&str>) -> Result<ListPage, R2Error>;
    pub async fn list_all_keys(&self, prefix: &str) -> Result<Vec<String>, R2Error>; // small prefixes only
}
impl BlobStore for R2BlobStore { /* delegates to the inherent methods */ }

// ingest/tkp1_codec.rs
pub const TKP1_MAGIC: &[u8; 4] = b"TKP1"; pub const TKP1_VERSION: u16 = 1;
pub const TKP1_KEYPOINT_COUNT: u16 = 17; pub const TKP1_HEADER_BYTES: usize = 24;
pub const TKP1_FRAME_BYTES: usize = 204; pub const CANONICAL_HZ: f32 = 10.0;
pub const MIN_SOURCE_HZ: f32 = 1.0; pub const MAX_SOURCE_HZ: f32 = 30.0;
pub struct Tkp1Error(pub String); // Display: "invalid TKP1 blob: <reason>"
pub struct DecodedTkp1 { pub frame_count: usize, pub source_sample_rate_hz: f32,
                         pub frames: Vec<Vec<u8>> }  // each frame 204 bytes
pub fn is_gap_frame(frame: &[u8]) -> bool;
pub fn decode_tkp1_header(bytes: &[u8]) -> Result<(usize, f32), Tkp1Error>;
pub fn decode_tkp1(bytes: &[u8]) -> Result<DecodedTkp1, Tkp1Error>;
pub fn encode_tkp1_header(frame_count: usize, source_sample_rate_hz: f32) -> [u8; 24];
pub fn encode_tkp1(decoded: &DecodedTkp1) -> Vec<u8>;

// ingest/tkp1.rs
pub const GZIP_BLOCK_BYTES: usize = 64 * 1024;
pub struct CanonicalResampler { pub out_count: usize, /* … */ }
impl CanonicalResampler {
    pub fn new(rate_hz: f32, frame_count: usize) -> Result<Self, Tkp1Error>;
    pub fn push(&mut self, frame: &[u8]) -> Vec<Vec<u8>>;
    pub fn finish(&self) -> Result<(), Tkp1Error>;
}
pub fn resample_to_canonical_10hz(decoded: &DecodedTkp1) -> Result<DecodedTkp1, Tkp1Error>;
pub fn crc32_ieee(data: &[u8]) -> u32;
pub fn canonical_gzip(tkp1_bytes: &[u8]) -> Vec<u8>;   // blocked framing, mtime 0
pub fn gunzip_capped(gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error>;
pub fn canonicalize_staged(staged_gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error>;
pub fn canonicalize_decoded(decoded: &DecodedTkp1) -> Result<Vec<u8>, Tkp1Error>;
```

## Verification (all run in `src/server-rust/`)

- `cargo test` — **59 passed, 0 failed** (cargo 1.100.1).
- `cargo clippy --all-targets -- -D warnings` — clean.
- `cargo fmt --check` — clean.

### SigV4 — how it was verified

- **Presigned URL golden pin** (from `src/r2/presign.test.ts`): fixed
  inputs (account `123456789012`, test keys, bucket `turnip-farm`,
  `2026-10-14T08:00:00Z`, key `poses/abcd.tkp1.gz`) produce signature
  `6315e2bed89e090156ea1d688947d476d8c8d260842fbd538b35fbe2d5f7ad3c`,
  and the full URL is asserted byte-for-byte. A test also asserts the
  canonical-request string matches the `presign.ts` construction
  (`host:…`, blank line, `host`, `UNSIGNED-PAYLOAD`).
- **Header-signature golden pin** (from `src/ingest/store.test.ts`):
  GET `poses/abcd.tkp1.gz` at `2026-10-28T12:00:00Z` produces
  signature `135b3f29ac31acdf20bf51b2a591b475ec95a61d83a623aaeab2632d38b81ba2`.
  A second test recomputes the expected `Authorization` header from the
  spec with an independent HMAC chain (not reusing any signer helper),
  for GET and for PUT (content-type + checksum headers signed) — a
  canonicalization slip in either side fails the comparison.
- The fake (`conformance/harness/upstreams/r2.ts`) recomputes the
  canonical request per `presign.ts` / `store.ts` with the same known
  credentials, so these pins are the same check it performs; the Rust
  code was also written to match its exact expectations (sorted query
  params, `request.search` without leading `?`, lowercase header names).

### Canonical gzip — how it was verified

- Fixtures were generated once with the Bun canonicalizer
  (`canonicalizeStaged` from `src/ingest/tkp1.ts`) over fixed inputs;
  the Rust tests assert `canonical_gzip` / `canonicalize_staged`
  output is **byte-identical** to the Bun output for all three
  fixtures (small 3-frame, big 1000-frame @10 Hz = 4 deflate blocks,
  big 1000-frame @30 Hz resampled). Decoded content is also asserted
  equal.
- Framing properties are asserted independently (what the conformance
  suite pins): single member, header `[1f 8b 08 00 00 00 00 00 00 ff]`
  (mtime 0, OS 0xff), standard decoders read it, a corrupted CRC byte
  is rejected.
- Deflate backend experiment (scratch crate, before writing the
  modules): `miniz_oxide` level 6 and stock zlib levels 0–9 all
  diverge from Bun's bytes; `zlib-ng` level 6 with a **fresh
  compressor per 64 KiB block** + `Z_SYNC_FLUSH` matches byte-for-byte
  on all three fixtures. That is why the crate pins
  `flate2` with `features = ["zlib-ng"]`. The per-block freshness
  mirrors Bun's `deflateRawSync`, which creates a new zlib context per
  call.
- Resampling: POSE_FORMAT §11.3 vectors (§11.1 digest
  `37ba29d3…95cac9`, 24 Hz → 2 frames with `0.52`, gap breaks
  interpolation on both sides, 30/25/5 Hz counts, 10 Hz byte-identical
  passthrough, interpolated-NaN → `0x7fc00000`), plus fail-closed
  mutations, non-gzip rejection, and the zip-bomb cap test.

### LIST XML

- `parse_list_xml` unit tests: keys, `<IsTruncated>true</IsTruncated>`,
  `<NextContinuationToken>`, truncated-without-token ends the listing.
- `R2BlobStore` tests with a stub transport: two pages followed via the
  continuation token, `list-type=2&prefix=staging%2F&max-keys=1000` on
  the first page, one fetch per `list_page` call, failed page →
  `R2 LIST failed: HTTP 500: `.

### Capped streams

- Mirrors `src/r2/client.test.ts` / `src/ingest/store.test.ts` with a
  stub transport: bytes under the cap, chunked bodies without
  content-length, declared length over the cap fast-rejects, a lying
  declared length errors the stream once counted bytes pass the cap,
  exactly-at-cap accepted, 404 → `None`, non-404 → `R2 GET … failed:
  <status>`. The `lieAboutLength` pinned quirk is covered by the
  counted-bytes branch (no Content-Length is trusted).

## Deliberate divergences from the Bun code (all behaviour-preserving)

- **TTLs**: `presign_put` / `presign_get` use 900 s, exactly as
  `presign.ts` (`PRESIGN_TTL_SEC`). The 60 s expiry applies only to
  the `R2Client::get_stream` / `delete_object` paths, which call
  `presign_url(…, 60, …)` directly as `client.ts` does.
- **`content-length` on PUT**: the Bun code adds it to the fetch init
  (unsigned). Here it is not added to the signed headers either;
  reqwest sets it automatically from the sized `Vec<u8>` body, so the
  wire bytes are identical.
- **`BlobUpload` has no `size` field**: the Bun body is a stream whose
  length is not known up front; here the body is a `Vec<u8>`, so
  `size == body.len()` by construction and the "body longer than its
  declared size" case cannot arise.
- **`canonicalize_staged` is batch, not streaming**: the Bun original
  streams because a staged upload is never held whole. Here the caller
  (`R2BlobStore::get` + worker) already caps the staged download at
  64 MiB, so the batch form has the same memory bound. The resampler
  itself is still incremental (`CanonicalResampler::push`, holding only
  the previous frame) for a future streaming port.
- **Clock injection** is a `fn() -> DateTime<Utc>` on the client/store
  (`with_clock` / `with_clock_and_max_bytes`); production uses
  `Utc::now`. The pure signing functions take `now` as a parameter.
- **TLS trust**: `R2Client::with_http_client` /
  `R2BlobStore::with_http_client` accept a caller-built
  `reqwest::Client`, so the foundation can inject one trusting the
  conformance harness's throwaway CA. The default client uses reqwest
  defaults (rustls + system proxy, so `HTTPS_PROXY` is honoured).

---

# Integration note — Apple auth slice (PR 2, auth workstream)

Self-contained Rust modules porting `src/auth/apple.ts`, `src/auth/sessions.ts`,
`src/auth/account.ts`, and `src/auth/notifications.ts`. They take the shared
`AppState` (config, deadpool pool, reqwest client, JWKS cache) and never
import a test-only helper. The coordinator merges them into the Rust server
built by the foundation builder.

## Files created

```
src/server-rust/src/auth/apple.rs         # JWKS verify, ES256 client secret, exchange, revoke
src/server-rust/src/auth/sessions.rs      # sign-in, signout, session auth (authenticate_client)
src/server-rust/src/auth/account.rs       # DELETE /api/account + delete_account_data + idle job
src/server-rust/src/auth/notifications.rs # POST /api/auth/apple/notifications
```

## (a) `pub mod` lines for `src/server-rust/src/lib.rs`

Add one line (alphabetical first):

```rust
pub mod auth;
```

## `src/server-rust/src/auth/mod.rs` (coordinator writes this)

Merge with the parallel admin-OIDC builder's modules. The Apple-auth slice
needs exactly these lines (order is the file order, not load-bearing):

```rust
pub mod account;
pub mod apple;
pub mod notifications;
pub mod sessions;
pub mod tokens;
```

## (b) `routes()` entries for `src/server-rust/src/server.rs`

Append these four entries to the `vec![...]` in `routes()` (after the
`GET /healthz` entry). Handler functions take `(Arc<AppState>, Request)` and
match the `handler(...)` wrapper already in use:

```rust
Route {
    method: Method::POST,
    pattern: &["api", "auth", "apple"],
    handler: handler(crate::auth::sessions::handle_sign_in),
},
Route {
    method: Method::POST,
    pattern: &["api", "auth", "signout"],
    handler: handler(crate::auth::sessions::handle_sign_out),
},
Route {
    method: Method::POST,
    pattern: &["api", "auth", "apple", "notifications"],
    handler: handler(crate::auth::notifications::handle_apple_notifications),
},
Route {
    method: Method::DELETE,
    pattern: &["api", "account"],
    handler: handler(crate::auth::account::handle_delete_account),
},
```

No other wiring is needed: the pre-route 10/min IP bucket for sign-in and
notifications already runs in `server.rs`, and the handlers take the per-IP
bucket as given. No new dependencies — `aes-gcm`, `ed25519-dalek`, `hkdf`,
`jsonwebtoken`, `p256` were already in the root `Cargo.toml`.

## (c) Public API

```rust
// auth/apple.rs
pub const APPLE_ISSUER: &str;              // "https://appleid.apple.com"
pub const APPLE_JWKS_URL: &str;            // "https://appleid.apple.com/auth/keys"
pub const APPLE_TOKEN_URL: &str;           // "https://appleid.apple.com/auth/token"
pub const APPLE_REVOKE_URL: &str;          // "https://appleid.apple.com/auth/revoke"
pub const CLOCK_TOLERANCE_SECONDS: u64;    // 60
pub const JWKS_REFETCH_COOLDOWN_MS: u64;   // 30_000 (jose's RemoteJWKSet cooldown)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleIdentity { pub sub: String, pub nonce: Option<String> }
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppleError { InvalidToken, Unavailable, Internal(String) }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleTokens { pub id_token: String, pub refresh_token: String }
pub async fn verify_identity_token(state: &AppState, token: &str) -> Result<AppleIdentity, AppleError>;
pub async fn verify_notification_payload(state: &AppState, token: &str) -> Result<serde_json::Value, AppleError>;
pub fn mint_client_secret(team_id: &str, key_id: &str, client_id: &str, private_key_pem: &str) -> Result<String, AppleError>;
pub async fn exchange_code(state: &AppState, authorization_code: &str) -> Result<AppleTokens, AppleError>;
pub async fn revoke_refresh_token(state: &AppState, refresh_token: &str) -> Result<(), AppleError>;

// auth/sessions.rs
pub fn unauthenticated(message: &str) -> Response<Body>;   // 401 + `WWW-Authenticate: Bearer`
pub fn bearer_token(request: &Request) -> Option<String>;   // `^Bearer +(\S+)$`, case-insensitive
pub async fn handle_sign_in(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_sign_out(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn authenticate_client(state: &AppState, request: &Request, allow_blocked: bool) -> Result<String, Response<Body>>;
//   Ok(user_id), or Err(the response to send). Used by every other builder's
//   authenticated handler; `allow_blocked` is for delete-account (and admin).

// auth/account.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountDeletion { Deleted, AppleUnavailable, BlobDeleteFailed }
pub async fn handle_delete_account(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn delete_account(state: &AppState, user_id: &str) -> anyhow::Result<AccountDeletion>;
pub async fn delete_account_data(state: &AppState, user_id: &str) -> anyhow::Result<()>;
pub const IDLE_ACCOUNT_MONTHS: i32;   // 24
pub const IDLE_ACCOUNT_BATCH: i64;    // 100
pub async fn delete_idle_accounts(state: &AppState) -> (usize, usize);  // (deleted, failed)

// auth/notifications.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationAction { ConsentRevoked, AccountDeleted, Ignored }
pub fn action_for_event_type(event_type: &str) -> NotificationAction;
pub fn parse_event(events: &serde_json::Value) -> Option<(String, String)>;  // object or JSON string
pub async fn handle_apple_notifications(state: Arc<AppState>, request: Request) -> Response<Body>;
```

## Behaviour notes (where the port differs in shape but not in answers)

- **JWKS cache (`AppState::jwks_cache`) is shared with the admin-OIDC
  builder.** Apple fetches merge into it by `kid` (upsert) instead of
  replacing it wholesale, so the auth service's keys survive an Apple
  refresh. A fetch failure on a fresh process is `Internal` (500); a
  refetch that still doesn't know the `kid` is `InvalidToken` (401); a
  refetch is attempted at most once per 30 s. Verification is RS256 via
  the `jsonwebtoken` crate (`DecodingKey::from_rsa_components`), with
  `iss`/`aud` required, `exp` required for identity tokens (60 s leeway),
  a present `exp` always validated for notifications, and `iat` rejected
  when more than 60 s in the future (what `jose` checks).
- **Client secret** is minted per call with `p256` directly (ES256,
  `kid` = `APPLE_KEY_ID`, `iss` = `APPLE_TEAM_ID`, `sub` = `APP_BUNDLE_ID`,
  `aud` = `https://appleid.apple.com`, `exp` = `iat` + 300 s). The fake
  Apple verifies it on every token/revoke call.
- **Error mapping** follows `src/auth/apple.ts` exactly: exchange
  `invalid_grant` → 401, other 4xx → 500, 5xx/unreachable/timeout → 503
  `APPLE_UNAVAILABLE`; revoke 5xx/unreachable → 503 with nothing deleted,
  other 4xx → deletion proceeds (logged). A JWKS outage on a fresh process
  is 500, not 401.
- **Sessions:** 90-day expiry, sliding expiry at most once a day, and
  `last_active_at` touched at most hourly, both with the SQL guards from
  the Bun code so concurrent requests can't double-slide. Sign-in purges
  *all* expired sessions (`DELETE FROM sessions WHERE expires_at < now()`)
  in the same transaction as the user upsert and session insert. A blocked
  user still gets a session; other endpoints answer 403 `ACCOUNT_BLOCKED`
  (except signout and delete-account). Missing/expired session → 401
  `UNAUTHENTICATED` + `WWW-Authenticate: Bearer`. The Apple identity-token
  `email`/`is_private_email` claims are never read or stored.
- **Account deletion** runs revoke-then-delete in order: revoke 503 aborts
  with nothing deleted; revoke 400 deletes anyway; corrupt stored
  ciphertext deletes anyway (logged). `delete_account_data` deletes both
  R2 blobs per attributed source (`r2_key` + `staging/<id>.tkp1.gz`) *before*
  the rows, then one transaction deleting the sources, both candidate tables
  (by the HKDF/HMAC account hash from `tokens.rs`), and the user row (which
  cascades sessions, consents, attribution, and reports). Any failure there
  is 500 `INTERNAL` with the rows surviving. `?contributions=keep|delete`
  are both ignored (full deletion). Retry after success is 401.
- **Notifications:** payload JWT verified with no `exp` required; `events`
  as an object or a JSON string; unknown type / unknown sub / missing
  type-or-sub → 200 no-op. `consent-revoked` deletes sessions and NULLs
  `apple_refresh_token`, contributions stay. `account-deleted` runs
  `delete_account_data` (R2 failure → 500, rows survive) and never calls
  the Apple revoke endpoint. `email-enabled`/`email-disabled` → 200, nothing
  stored. The handler never logs the payload or events.
- **Body errors:** a non-object/over-cap/missing-field sign-in body is 422
  with the Bun message
  `"identity_token, authorization_code, and nonce must be non-empty strings"`;
  a missing/non-string/empty notification `payload` is 422
  `"payload must be a non-empty string"`. An over-cap body keeps the
  `BodyTooLargeError` shape (`details.maxBytes`).

## ⚠️ `tokens.rs` needed a minimal compile fix (was never compilable)

The committed `src/server-rust/src/auth/tokens.rs` was never in the module
tree, so nothing compiled it. Against the root lockfile (rand 0.9.5,
aes-gcm 0.10.3) it does not compile: in rand 0.9 `OsRng` implements only
`TryRngCore`, not `RngCore` (`fill_bytes` doesn't exist on it), and
`KeyInit::new_from_slice` returns `Result<Self, InvalidLength>`, not the
cipher. Commit `12ce213` fixes exactly that, behaviour unchanged
(`try_fill_bytes` + `expect`, `new_from_slice` + `expect` — the key is
statically 32 bytes). No other `tokens.rs` line was touched. If the
coordinator would rather keep `tokens.rs` byte-identical to the tokens
builder's commit, the crate cannot compile — there is no feature
combination that makes those two APIs exist.

## Verification (with the wiring above applied temporarily, then reverted)

- `cargo clippy --all-targets -- -D warnings` — clean.
- `cargo test` — **103 passed, 0 failed** (13 of them the auth unit tests:
  client-secret JWT shape + signature verification, garbage-key rejection,
  bearer-token regex cases, RFC 3339 truncation, notification event
  dispatch + `parse_event` object/string/rejection cases, plus the 6
  pre-existing `tokens.rs` tests).
- `bun run test:conformance:bun -- tests/auth-apple.test.ts tests/auth-signout.test.ts tests/auth-notifications.test.ts tests/account.test.ts` — **37 pass, 0 fail**.
- `bun run test:conformance:rust -- <same four files>` — **25 pass,
  12 fail, all 12 only because `POST /api/consent` (another builder's
  route) is missing**: every failure is `consent failed: 404` in the test
  setup, or a 404 where the test expected `/api/consent`'s 204/403.
  The 12 are: account (6: success, revoke-5xx, revoke-400, R2-failure,
  retry-after-success, contributions query), auth-apple (2: re-sign-in
  rotates, blocked user), auth-notifications (3: consent-revoked,
  account-deleted, R2-failure), auth-signout (1: second session survives).
- Those 12 behaviours were verified on Rust a second way, with a temporary
  scratch test (`conformance/tests/zz-scratch-auth-verify.test.ts`,
  deleted after the run) that seeds the consent row directly with
  `seedConsent` and probes session survival with `DELETE /api/account`
  instead of `POST /api/consent`: **11 pass, 0 fail**. The one behaviour
  the scratch could not probe is the blocked-user 403 half of
  auth-apple's "a blocked user still gets a session" test — its sign-in
  half is green in the real run, and the 403 branch is the same
  `authenticate_client` code path; it needs any other builder's
  authenticated route (e.g. `/api/consent`) to observe.
- `rustfmt --check` clean on the four new files. (Pre-existing fmt drift
  in `src/server-rust/src/bin/healthcheck.rs` and in `tokens.rs`'s
  untouched lines was left alone.)
- No test-only code in the server; no Bun source, conformance test, or
  other directory was touched. Nothing was pushed; branch
  `rust-backend-auth` only.

---

# Integration note — Admin OIDC (auth_client + admin) (PR 2, admin-auth workstream)

A port of `src/auth/auth-client.ts` (the admin-used subset) and
`src/auth/admin.ts` to Rust. Files created (plus the `tokens.rs` compile
repair below):

```text
src/server-rust/src/auth/auth_client.rs   # OIDC client: discovery, JWKS, PKCE code flow,
                                          # token endpoint, revocation, end-session, SETs
src/server-rust/src/auth/admin.rs         # admin sessions + the five routes' handlers
```

No other directory was touched. No `mod.rs` was created — the coordinator
writes `src/server-rust/src/auth/mod.rs` at integration (it must also
declare the parallel Apple-auth builder's modules; do not let the two
builders' `mod.rs` files collide).

## (a) `pub mod` lines for `src/server-rust/src/lib.rs`

```rust
pub mod auth;
```

(one line; place it with the other `pub mod` declarations). And the
coordinator-written `src/server-rust/src/auth/mod.rs`:

```rust
pub mod admin;
pub mod auth_client;
pub mod tokens;
```

## (b) `routes()` entries for `src/server-rust/src/server.rs`

Add these five entries to `routes()` (the foundation's pre-route
`admin_ip` 60/min limit already covers `/api/admin/*` and `/auth/*`, so
nothing else is needed there):

```rust
Route {
    method: Method::GET,
    pattern: &["auth", "login"],
    handler: handler(crate::auth::admin::handle_admin_login),
},
Route {
    method: Method::GET,
    pattern: &["auth", "callback"],
    handler: handler(crate::auth::admin::handle_admin_callback),
},
Route {
    method: Method::POST,
    pattern: &["auth", "logout"],
    handler: handler(crate::auth::admin::handle_admin_logout),
},
Route {
    method: Method::POST,
    pattern: &["auth", "events"],
    handler: handler(crate::auth::admin::handle_auth_events),
},
Route {
    method: Method::GET,
    pattern: &["api", "admin", "session"],
    handler: handler(crate::auth::admin::handle_admin_session),
},
```

The other `/api/admin/*` routes belong to the pipeline builder; they call
`require_admin_session` (below) instead of re-implementing the lookup.

## (c) Public API

```rust
// auth_client.rs
pub const LOGIN_COOKIE: &str = "__Host-login";
pub struct AuthClientOptions { pub issuer: String, pub back_channel_url: Option<String>,
    pub client_id: String, pub client_secret: Option<String>, pub redirect_uri: String,
    pub audience: Option<String> }
impl AuthClientOptions { pub fn from_admin_config(config: &AdminAuthConfig) -> Self }
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError { InvalidGrant(String), Unavailable(String), InvalidToken(String),
    LoginError(LoginErrorCode, Option<String>), Other(String) }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginErrorCode { NoLoginCookie, LoginExpired, StateMismatch, AuthorizationError, MissingCode }
pub struct AccessClaims { pub iss: String, pub sub: String, pub aud: serde_json::Value,
    pub iat: f64, pub exp: f64, pub sid: String, pub username: String, pub name: String,
    pub role: String }
pub struct IdClaims { pub iss: String, pub sub: String, pub aud: serde_json::Value,
    pub iat: f64, pub exp: f64, pub nonce: Option<String>, pub auth_time: Option<f64>,
    pub amr: Option<Vec<String>>, pub email: Option<String>, pub email_verified: Option<bool> }
#[derive(Debug, Clone, Default)]
pub struct StartLoginOptions { pub return_to: Option<String>, pub max_age: Option<i64>,
    pub prompt: Option<String>, pub login_hint: Option<String> }
pub struct StartLogin { pub redirect_url: String, pub login_cookie: String }
pub struct Login { pub claims: AccessClaims, pub id_claims: IdClaims, pub access_token: String,
    pub refresh_token: Option<String>, pub return_to: String, pub clear_cookie: String }
pub struct Refreshed { pub claims: AccessClaims, pub access_token: String,
    pub refresh_token: Option<String> }
pub struct AuthEvent { pub event_type: String, pub jti: String, pub sub: Option<String>,
    pub sid: Option<String>, pub role: Option<String>, pub id: Option<String>,
    pub invite: Option<String> }
impl AuthClient {
    pub fn new(options: AuthClientOptions, http_client: reqwest::Client) -> Self;
    pub fn new_with_clock(options: AuthClientOptions, http_client: reqwest::Client,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self;   // unit tests
    /// The client for this server's admin config, sharing one discovery /
    /// JWKS cache for the process. `None` when admin sign-in is off.
    pub fn for_state(state: &AppState) -> Option<Arc<AuthClient>>;
    pub async fn start_login(&self, options: &StartLoginOptions) -> Result<StartLogin, AuthError>;
    pub async fn finish_login(&self, query: &str, cookie_header: Option<&str>) -> Result<Login, AuthError>;
    pub async fn refresh(&self, refresh_token: &str) -> Result<Refreshed, AuthError>;
    pub async fn verify_access_token(&self, jwt: &str) -> Result<AccessClaims, AuthError>;
    pub async fn revoke(&self, refresh_token: &str) -> Result<(), AuthError>;
    pub async fn read_event(&self, body: &str) -> Result<AuthEvent, AuthError>;
    pub async fn logout_url(&self, post_logout_redirect: Option<&str>) -> Result<String, AuthError>;
}
pub fn read_cookie(header: Option<&str>, name: &str) -> Option<String>;

// admin.rs
pub const ADMIN_ROLE: &str = "admin";
pub const ADMIN_COOKIE: &str = "__Host-turnip-admin";
pub const ADMIN_SESSION_TTL_S: i64 = 12 * 60 * 60;   // 43200
pub const ADMIN_MAX_AGE_S: i64 = 24 * 60 * 60;       // 86400
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSession { pub id: String, pub username: String, pub role: String }
pub async fn handle_admin_login(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_admin_callback(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_admin_logout(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_auth_events(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_admin_session(state: Arc<AppState>, req: Request) -> Response<Body>;
pub fn is_same_origin(req: &Request, origin: &str) -> bool;
/// Deletes expired admin sessions; run with the retention jobs.
pub async fn purge_expired_admin_sessions(pool: &DbPool) -> Result<u64, ApiError>;
```

### The shared seam — exact `require_admin_session` signature

```rust
pub async fn require_admin_session(
    state: &AppState,
    req: &Request,
) -> Result<AdminSession, ApiError>
```

This is the one session lookup every admin route uses — the pipeline
builder's `/api/admin/*` routes call it too. Semantics, exactly as
`authenticateAdmin` in `src/auth/admin.ts`:

- `ADMIN` config absent → `Err` 404 `NOT_FOUND` "Not found".
- Non-GET/HEAD with an `Origin` other than the origin of
  `AUTH_REDIRECT_URI` → `Err` 403 `FORBIDDEN` "Admin writes must come
  from the farm's own pages". The Origin check runs **before** any
  session lookup.
- No cookie, or a cookie that is not 43 base64url chars → `Err` 401
  `UNAUTHENTICATED` "Sign in at /auth/login".
- No live row (`token_hash` match and `expires_at > now()`) → 401.
- Row not yet due for re-check (`recheck_at > now()`): returns the
  session when its role is `admin`, else 401.
- Row due: refreshes over the back channel. Refresh token null → the row
  is deleted, 401. Refresh finds a non-`admin` role, or `InvalidGrant` /
  `InvalidToken` → the row is deleted, 401. Refresh `Unavailable` →
  the session passes through when `verified_at` is within the last hour
  and the stored role is `admin`, else `Err` 503 `AUTH_UNAVAILABLE`
  "The sign-in service is unreachable; retry later". Any other failure
  → `Err` 500 `INTERNAL`. A successful refresh updates the row
  (`role`, `username`, `refresh_token` when rotated, `recheck_at` from
  the new access token's `exp`, `verified_at = now()`) and returns the
  refreshed session.

### Response-header contract the pipeline builder must follow

`ApiError` carries no headers, so the 401's `Cache-Control: no-store`
(which `authenticateAdmin`'s `unauthenticated()` sets) is added by a
helper — **use it, not a bare `into_response()`, for
`require_admin_session` failures**:

```rust
pub fn admin_auth_error_response(error: ApiError) -> Response<Body>
// into_response(), plus `Cache-Control: no-store` iff the status is 401.
// The 403 / 404 / 503 from require_admin_session carry no extra header.
```

Success responses of admin GETs also carry `Cache-Control: no-store`
(as `src/admin.ts` does for its own handlers); that is each handler's
own job — `handle_admin_session` does it, the pipeline handlers must do
it for theirs. Redirects from the `/auth/*` handlers carry
`Cache-Control: no-store` plus `Location` (and the `Set-Cookie` values,
in order: login-clear before session cookie on the callback).

## Behaviour notes (all pinned by the conformance suite)

- Cookies are byte-identical to the Bun server's modulo the masked
  token: `__Host-turnip-admin=<43 chars>; Path=/; Secure; HttpOnly;
  SameSite=Lax; Max-Age=43200` (clear: `Max-Age=0`), login cookie
  `__Host-login=<base64url JSON>; Path=/; Secure; HttpOnly; SameSite=Lax;
  Max-Age=300` (clear: `Max-Age=0`).
- Discovery is cached forever per process; a failed fetch is not cached.
  JWKS: 1 h TTL, at most one fetch per 30 s, stale keys keep verifying
  while auth is unreachable. The cache lives in a per-process registry
  inside `auth_client.rs` (`AuthClient::for_state`), keyed by the admin
  config — the foundation's `AppState` has no auth-client slot, and the
  reserved `jwks_cache` slot is left for the Apple builder.
- JWT verification is manual Ed25519 (`ed25519-dalek`), not
  `jsonwebtoken`: `alg` pinned to `EdDSA`, `typ` matched
  case-insensitively (`at+jwt` access, `jwt` ID, `secevent+jwt` SET),
  `crit` refused, `kid` required, signature over `header.payload`,
  `iss`, `aud` (string or array), `iat` (30 s leeway), `exp` (30 s
  leeway; not checked for SETs). Access tokens require string
  `sub`/`sid`/`username`/`name`/`role`. ID tokens: `azp` checked when
  `aud` is a multi-element array, `nonce` digest-compared with the login
  cookie's nonce, `sub` must match the access token's, `auth_time`
  required and within `max_age` (86400, always set) when `max_age` was
  asked or the login was fresh. `amr` containing `"mfa"` is checked by
  the callback handler, not the client (Bun checks it in `admin.ts`).
- Back-channel rewriting: issuer-based URLs (discovery, JWKS, token,
  revocation) are rewritten to `AUTH_BACKCHANNEL_URL` when set, only
  when they start with the issuer base; the authorize and end-session
  URLs go to the browser unrewritten.
- Token endpoint auth is Basic over the form-encoded
  `client_id:client_secret` pair; `invalid_grant` → `InvalidGrant`,
  429 → `Unavailable`, anything else non-2xx → `Other` (→ 500 in the
  handlers, except where the Bun code maps it: login → `unavailable`
  redirect only on `Unavailable`; callback → `failed` on
  `LoginError`/`InvalidToken`/`InvalidGrant`, `unavailable` on
  `Unavailable`; events → 422 on `InvalidToken`, 503 on `Unavailable`).
- SET dispatch: the `events` object must carry exactly one type; known
  types require their fields as strings (`session.ended: sid`,
  `access.changed: sub` + `role` string-or-null, `user.disabled` /
  `user.deleted: sub`, `invite.accepted: invite, sub`,
  `credential.revoked: sub, id`); unknown types return with `type` +
  `jti` only and are acknowledged (204, no-op).
- Events body cap is 64 KiB: over it is 422 `VALIDATION_ERROR` "Event
  too large" (checked on the already-read body; the server's bare 413
  still fires first past 1 MiB).
- DB notes: `tokio-postgres` is built **without** its `uuid`/`chrono`
  features, so rows are read as `id::text`, booleans (`due`/`fresh`
  computed in SQL, as in the Bun query), and `to_timestamp(exp)` with
  an `f64`; the refresh UPDATE matches its row by `token_hash`, not by
  `id` — a `WHERE id = $5::uuid` with a `String` fails at serialize
  time ("error serializing parameter 4"). `expires_at` is written as
  `now() + ($8::bigint * interval '1 second')`.

## What was NOT ported

- `introspect` / `forget` from `auth-client.ts`: no admin route uses
  introspection, and there is no introspection cache here for SET
  handling to forget. The pipeline / API-key builder can add it to
  `AuthClient` later if a route needs it.

## `tokens.rs` compile repair (pre-existing, not mine to redesign)

The committed `tokens.rs` did not compile against the pinned deps, so
`cargo clippy` / `cargo test` could not pass at all: rand 0.9's `OsRng`
only implements `TryRngCore` (no `RngCore::fill_bytes`), and aes-gcm
0.10's `Aes256Gcm::new_from_slice` returns a `Result`. Minimal repair,
behaviour unchanged (the 32-byte key always has a valid length; the OS
RNG failure now panics with "the OS RNG is available" instead of being
unrepresentable):

```rust
use rand::TryRngCore;   // was: use rand::RngCore;
OsRng.try_fill_bytes(&mut bytes).expect("the OS RNG is available");
let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| aes_gcm::Error)?;
```

(two `try_fill_bytes` sites, two `new_from_slice` sites). If the
coordinator prefers the repair to land separately, it applies cleanly
on its own — my modules only use `new_session_token`, `sha256_hex`,
`b64url_encode` / `b64url_decode` from `tokens.rs`.

## Verification (all run with the temporary wiring below, then reverted)

- `cargo clippy --all-targets -- -D warnings` — clean.
- `cargo test` — **107 passed, 0 failed** (lib; includes 11 new
  `auth_client` unit tests: OIDC claim checks — required claims, wrong
  alg/typ/issuer/audience, expiry, future `iat`, tampered payload,
  `typ` case-insensitivity, ID-token `typ`/`aud` — and SET event type
  dispatch — exactly-one-event, required fields per type,
  `access.changed` role null vs string, unknown types — plus login
  cookie round-trip, authorize-URL/S256 challenge, back-channel
  rewrite, JWK import refusal, `same_digest`/`form_encode`).
- `cargo fmt --check` on the two new files — clean. (Repo-wide
  `cargo fmt --check` is **not** clean on the pinned 1.97.0 toolchain:
  untouched foundation files — `config.rs`, `errors.rs`, `server.rs`,
  `ratelimit.rs`, `static_files.rs`, `healthcheck.rs`, and `tokens.rs`
  itself — all show diffs too. Pre-existing drift, not mine.)
- `bun run test:conformance:rust -- tests/admin.test.ts` — **14 pass,
  13 fail**, every failure being the missing pipeline-builder route:
  each failing assertion receives 404 from `GET /api/admin/sources`
  or `PUT /api/admin/sources/:id/holdout`. The 14 passing tests cover
  the whole login flow, all callback failures (state mismatch, no code,
  non-admin role + revoke, no-MFA + revoke, auth down at login, provider
  error, stale `auth_time`), the admin-off 404s, `GET /api/admin/session`
  200/401, and the logout/event 422/503 paths that do not probe through
  `/api/admin/sources`.
- The re-check / events / logout paths that `admin.test.ts` can only
  probe through `/api/admin/sources` were verified through
  `GET /api/admin/session` instead, with a scratch test (7 tests, all
  passing on Rust, deleted afterwards): due-session refresh moves
  `verified_at` and pushes `recheck_at` into the future; refresh
  finding a non-admin role, an unknown refresh token, and a missing
  refresh token each 401 and delete the row; auth down passes a fresh
  session through and 503s a stale one; `session.ended` /
  `user.disabled` / `access.changed` (promote + demote) take effect;
  logout deletes the row and the session is 401 after.
- `bun run test:conformance:bun -- tests/admin.test.ts` — **27 pass,
  0 fail** (the Bun baseline for the same file).

## How the verification wiring was done (reverted before committing)

The final tree intentionally contains **no** `mod.rs` and no edits to
`lib.rs` / `server.rs`, per the task. For verification only, this wiring
was applied locally, tested, then reverted (`git checkout` on the two
files, `mod.rs` deleted) — the committed tree needs exactly the (a)/(b)
lines above to compile:

```text
src/server-rust/src/auth/mod.rs (temporary):
    pub mod admin;
    pub mod auth_client;
    pub mod tokens;
src/server-rust/src/lib.rs (temporary): added `pub mod auth;`
src/server-rust/src/server.rs (temporary): the five routes() entries of (b)
```

---

# Integration note — CONTRIB slice (PR 2, contrib workstream)

Ports of `src/contrib/*`, `src/consent.ts`, `src/region.ts`,
`src/labels.ts`, `src/reports.ts`, `src/export.ts`, plus the ingest
worker (`src/ingest/worker.ts`). The coordinator merges them into the
Rust server built by the foundation builder. The R2/S3 workstream's
note above is untouched; this section is the contrib workstream's.

## Files created

```
src/server-rust/src/contrib/mod.rs       # shared helpers: session auth, consent gate,
                                         # per-user rate limit, pipeline-key auth,
                                         # heavy-jobs semaphore, blob-verification slots,
                                         # lenient body parse
src/server-rust/src/contrib/validate.rs  # video_id / source-key / UUID-v4 validators,
                                         # JS-integer + UTF-16 length, label/provenance reads
src/server-rust/src/contrib/region.rs    # storefront_country gate (31 blocked codes)
src/server-rust/src/contrib/consent.rs   # POST /api/consent
src/server-rust/src/contrib/sources.rs   # POST/GET/DELETE /api/sources[/:id[/pose]]
src/server-rust/src/contrib/clips.rs     # POST /api/clips, POST /api/clips/:id/labels
                                         # (+ #97 clip-row lock — see below)
src/server-rust/src/contrib/labels.rs    # POST /api/labels/candidates,
                                         # POST /api/labels/synonyms,
                                         # GET /api/labels/export
src/server-rust/src/contrib/reports.rs   # POST /api/reports
src/server-rust/src/ingest/worker.rs     # ingest_staged_source, poll_staging_once,
                                         # start_ingest_poller
conformance/tests/clips.test.ts          # + #97 test (five concurrent same-label replaces)
```

No Bun source, foundation core file, or other directory was touched.
The foundation files (`config.rs`, `errors.rs`, `db.rs`, `server.rs`,
`static_files.rs`, `ratelimit.rs`, `lib.rs`, `main.rs`,
`Cargo.toml`) and the `r2/` + `ingest/` modules (except the one-line
`pub mod worker;` addition below) are unmodified in this workstream's
commit; the routes and the poller start were wired only temporarily,
in the worktree, to run the verification below, then reverted.

## (a) Cargo.toml — one feature flag (required)

No new crates: every crate the contrib modules use is already in the
root `Cargo.toml` (pinned versions from the R2 workstream / budget, see
above): `hmac` (0.12.1, candidate-HMAC + manual HKDF), `subtle`
(constant-time pipeline-key compare), `sha2`, `base64`, `hex`,
`regex`, `chrono`, `serde_json` (with `preserve_order`), `tokio`
(full), `deadpool-postgres`, `tokio-postgres`, `uuid` (v4),
`reqwest`. But one feature flag must be added — without it, a `&str`
cannot bind to a `$1::uuid` parameter (`WrongType { postgres: Uuid,
rust: "&str" }`, caught by the `cargo test` run below), and neither
can a `uuid::Uuid` value (the `ToSql` impl lives behind the feature):

```toml
tokio-postgres = { version = "0.7.13", features = ["with-uuid-1"] }
```

The same flag also fixes a latent foundation issue:
`contrib::authenticate_client` binds the session id (`String`) to
`$1::uuid` in the slide-expiry UPDATE — it only fires for sessions
older than a day, so the conformance suite never reaches it, but it
would fail the same way in production. No `with-chrono-0_4` needed:
timestamptz values are selected as text (`to_char(...)`) everywhere.
Regenerate `Cargo.lock` at merge (the flag pulls `uuid` into
tokio-postgres's dependency list; `uuid` is already in the lock).

## (b) lib.rs — one line

```rust
pub mod contrib;
```

(alphabetically first, before `pub mod config;`).

`src/server-rust/src/ingest/mod.rs` also needs one line:

```rust
pub mod worker;
```

## (c) routes() entries for server.rs

```rust
Route { method: Method::POST, pattern: &["api", "consent"],
        handler: handler(crate::contrib::consent::handle_post_consent) },
Route { method: Method::POST, pattern: &["api", "sources"],
        handler: handler(crate::contrib::sources::handle_register_source) },
Route { method: Method::GET, pattern: &["api", "sources", ":id"],
        handler: handler(crate::contrib::sources::handle_get_source) },
Route { method: Method::DELETE, pattern: &["api", "sources", ":id"],
        handler: handler(crate::contrib::sources::handle_delete_source) },
Route { method: Method::GET, pattern: &["api", "sources", ":id", "pose"],
        handler: handler(crate::contrib::sources::handle_get_source_pose) },
Route { method: Method::POST, pattern: &["api", "clips"],
        handler: handler(crate::contrib::clips::handle_post_clips) },
Route { method: Method::POST, pattern: &["api", "clips", ":id", "labels"],
        handler: handler(crate::contrib::clips::handle_post_clip_labels) },
Route { method: Method::POST, pattern: &["api", "labels", "candidates"],
        handler: handler(crate::contrib::labels::handle_post_label_candidates) },
Route { method: Method::POST, pattern: &["api", "labels", "synonyms"],
        handler: handler(crate::contrib::labels::handle_post_label_synonyms) },
Route { method: Method::GET, pattern: &["api", "labels", "export"],
        handler: handler(crate::contrib::labels::handle_get_labels_export) },
Route { method: Method::POST, pattern: &["api", "reports"],
        handler: handler(crate::contrib::reports::handle_post_report) },
```

All handlers have the foundation shape
`async fn(Arc<AppState>, Request) -> Response<Body>`; the `:id`
captures are read from `request.params` inside the handler. The
per-user 60/min bucket is taken inside each contribution POST handler
and `POST /api/reports`, after authentication; the region gate on
`POST /api/consent` and `POST /api/sources` runs before auth, on the
lenient-parsed body.

## (d) Public API + where the ingest poller starts

```rust
// contrib/mod.rs — shared helpers (import these; do not reimplement)
pub fn sha256_hex(text: &str) -> String;
pub fn to_iso_ms(dt: DateTime<Utc>) -> String;                    // RFC 3339 ms + Z
pub fn not_found() -> ApiError;
pub fn invalid(message: impl Into<String>, details: Value) -> ApiError;
pub fn empty_response(status: StatusCode) -> Response<Body>;
pub async fn pool_client(state: &AppState) -> Result<deadpool_postgres::Client, ApiError>;
pub fn pool(state: &AppState) -> &DbPool;
pub fn parse_body_lenient(req: &Request, max_bytes: usize) -> Result<Option<Value>, ApiError>;
    // over-cap → Err(422 maxBytes); non-object/invalid JSON → Ok(None),
    // NOT an error (Bun's readJsonObject returns null there, so the
    // region gate answers 403 rather than a 422 "body must be a JSON object")
pub async fn authenticate_client(state: &AppState, req: &Request) -> Result<String, Response<Body>>;
    // Ok(user_id); Err(response) is the 401/403 to send
pub async fn require_consent(state: &AppState, user_id: &str) -> Result<(), Response<Body>>;
pub fn take_user_rate_limit(state: &AppState, user_id: &str) -> Option<Response<Body>>;
pub fn authenticate_pipeline(state: &AppState, req: &Request) -> Option<Response<Body>>;
    // None = proceed; Some(response) = 401. Constant-time compare
    // (subtle::ConstantTimeEq) against config.pipeline_key. SHARED with
    // the models/quarantine builder — import it from here.
pub fn r2_config(state: &AppState) -> R2Config;
pub fn r2_client(state: &AppState) -> R2Client;       // presigned URLs, blob fetch/delete
pub fn r2_blob_store(state: &AppState) -> R2BlobStore; // header-signed staging store
pub fn heavy_jobs() -> &'static Arc<Semaphore>;        // one permit, shared by export + ingest
pub const BLOB_VERIFICATION_CONCURRENT: usize = 2;
pub const BLOB_VERIFICATION_QUEUED: usize = 8;
pub const BLOB_VERIFICATION_RETRY_AFTER_S: u64 = 5;
pub struct BlobSlotGuard; // dropping frees the slot
pub async fn take_blob_verification_slot() -> Result<BlobSlotGuard, ()>; // Err(()) → 429
pub fn json_ok(value: Value) -> Response<Body>;

// contrib/validate.rs
pub fn is_video_id(s: &str) -> bool;        // 64-char lowercase hex
pub fn is_source_key(s: &str) -> bool;      // 43-char base64url
pub fn is_uuid(s: &str) -> bool;            // UUID v4 only (version 4, variant [89ab])
pub fn is_video_id_value(v: &Value) -> bool; // + is_source_key_value / is_uuid_value
pub fn as_js_integer(v: &Value) -> Option<i64>; // i64/u64, or f64 with zero fraction
pub fn js_len(s: &str) -> usize;            // UTF-16 code units, as JS .length
pub fn trim_ascii_whitespace(s: &str) -> &str;
pub fn collapse_ascii_whitespace(s: &str) -> String;
pub struct Label { pub name: String, pub origin: String }
pub fn read_labels(raw: &Value) -> Result<Vec<Label>, (String, String)>; // (path, message)
pub struct Provenance { pub proposal_model_version: Option<String>,
                        pub suggested_names: Vec<String>, pub suggestions_withheld: bool }
pub fn read_provenance(c: &serde_json::Map<String, Value>) -> Result<Provenance, (String, String)>;
pub fn provenance_problem(p: &Provenance, labels: &[Label]) -> Option<(String, String)>;
pub fn normalize_name(name: &str) -> String; // trim + collapse + lowercase
pub const LABEL_ORIGINS: [&str; 3] = ["typed", "vocabulary", "model"];

// contrib/region.rs
pub const BLOCKED_STOREFRONT_COUNTRIES: [&str; 31]; // EU 27 + ISL/LIE/NOR + GBR
pub enum StorefrontRead { Missing, Invalid, Code(String) }
pub fn read_storefront_country(body: Option<&Value>) -> StorefrontRead;
pub fn refuse_storefront(body: Option<&Value>) -> Option<Response<Body>>; // 403 before auth
pub fn invalid_storefront_country(body: Option<&Value>) -> Option<Response<Body>>; // 422 after auth

// contrib/consent.rs
pub const RETENTION_UNTIL_DELETION_DISCLOSURE: u32 = 3;
pub async fn require_consent(state: &AppState, user_id: &str) -> Result<(), Response<Body>>;
pub async fn handle_post_consent(state: Arc<AppState>, req: Request) -> Response<Body>;

// contrib/sources.rs
pub async fn handle_register_source(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_get_source(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_get_source_pose(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_delete_source(state: Arc<AppState>, req: Request) -> Response<Body>;

// contrib/clips.rs
pub async fn handle_post_clips(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_post_clip_labels(state: Arc<AppState>, req: Request) -> Response<Body>;

// contrib/labels.rs
pub const LABEL_CANDIDATE_TTL_DAYS: u32 = 30;
pub const MAX_CANDIDATES_PER_REQUEST: usize = 20;
pub const MAX_CANDIDATE_LENGTH: usize = 64;
pub const MAX_SYNONYMS_PER_REQUEST: usize = 20;
pub const HOLD_BACK_MIN_CONTRIBUTORS: i32 = 5;
pub const EXPORT_PAGE_LIMIT: i64 = 10_000;
pub const EXPORT_FETCH_ROWS: i64 = 1000;
pub async fn vocabulary(state: &AppState) -> Result<HashSet<String>, ApiError>;
pub fn unknown_names(vocab: &HashSet<String>, names: &[&str]) -> Vec<String>;
pub fn unknown_label_response(names: Vec<String>, details: Value) -> ApiError;
pub fn derive_candidate_key(secret: &[u8; 32]) -> [u8; 32]; // manual HKDF-SHA-256, no new dep
pub fn candidate_account_hash(key: &[u8; 32], user_id: &str) -> String; // HMAC-SHA-256 hex
pub fn encode_cursor(row_cursor: &str, clip_id: &str, trick_name: &str) -> String;
pub async fn handle_post_label_candidates(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_post_label_synonyms(state: Arc<AppState>, req: Request) -> Response<Body>;
pub async fn handle_get_labels_export(state: Arc<AppState>, req: Request) -> Response<Body>;

// contrib/reports.rs
pub async fn handle_post_report(state: Arc<AppState>, req: Request) -> Response<Body>;

// ingest/worker.rs
pub const R2_5XX_IN_A_ROW_FOR_ERROR: u32 = 3;
pub struct IngestError { pub reason: String, pub detail: Option<String> }
    // Display: "ingest failed [<reason>]" / "ingest failed [<reason>]: <detail>"
pub enum IngestFailure { Ingest(IngestError), R2(R2Error), Db(String) }
pub enum IngestResult { Ingested { sha256: String }, NothingStaged }
pub async fn ingest_staged_source(store: &dyn BlobStore, pool: &DbPool, source_id: &str)
    -> Result<IngestResult, IngestFailure>;   // under the heavy-jobs permit
pub async fn poll_staging_once(store: &dyn BlobStore, pool: &DbPool)
    -> Result<PollSummary, R2Error>;          // LIST errors propagate; per-source failures collected
pub struct PollSummary { pub checked: usize, pub ingested: usize, pub failed: usize,
                         pub failures: Vec<(String, String)> }
pub fn start_ingest_poller(state: Arc<AppState>) -> Option<tokio::task::JoinHandle<()>>;
    // None when config.ingest_interval_ms is 0. First tick immediately,
    // then every interval; polls never overlap (the tick is awaited in a
    // single task). Log lines (stdout/stderr, as in worker.ts):
    //   "ingest poll: <ingested> ingested, <failed> failed of <checked> staged" (checked > 0)
    //   "ingest failed for <sourceId>: ingest failed [<reason>]" (per-source, stderr)
    //   "ingest poll skipped: R2 LIST answered HTTP 500 (no code), next try in 100ms"
    //     (first two R2 5xx in a row, stderr)
    //   "ingest poll failed: <err>" (third 5xx in a row, or any non-5xx LIST failure, stderr)
```

### Where the ingest poller starts

In `server::run()`, after the `AppState` is built (mirroring
`src/index.ts`, which starts the poller at boot alongside the
retention job — the retention job is the pipeline builder's, not
this workstream's):

```rust
let _ingest_poller = crate::ingest::worker::start_ingest_poller(Arc::clone(&state));
```

Keep the returned `JoinHandle` alive for the server's lifetime
(bind it in `run()`); dropping it detaches the task but the poller
keeps running — bind it so shutdown can abort it. The poller builds
its own `R2BlobStore` from `state.config.r2` via
`contrib::r2_config` (note: `config::R2Config` and `r2::R2Config`
are distinct types — do not pass `state.config.r2` directly to
`R2BlobStore::with_http_client`) and the foundation's
`state.http_client`, so the harness proxy + CA apply.

### Deliberate divergences from the Bun code (all behaviour-preserving)

- **Blob verification holds the slot across the whole fetch**: the
  Bun code takes the slot around `getStream` + hash; here the
  `BlobSlotGuard` is held across `get_stream` + `collect_bytes` +
  SHA-256, so the 11th concurrent submission still answers 429
  (`Retry-After: 5`).
- **Export reads the page into `Vec<Value>`**: Bun streams rows
  through a `DECLARE`/`FETCH 1000` cursor into JSON text. The Rust
  port uses the same cursor + fetch loop, but collects the page's
  rows as values (bounded by the 10,000-row page limit) before
  serializing; the heavy-jobs permit is held for the whole page read.
  The response `Content-Type` is `application/json;charset=utf-8`,
  not plain `application/json`.
- **`since` cursor decode accepts padded base64url too**: Bun's
  `Buffer.from(since, "base64url")` accepts padding; the Rust decode
  tries unpadded first, then padded. Cursors the server mints are
  unpadded.
- **Report `reason` trimming uses Rust's Unicode `trim`**: Bun uses
  JS `trim` (Unicode whitespace); Rust's `str::trim` is the same
  character class for all practical inputs.
- **Ingest is batch, not streaming**: `canonicalize_staged` takes
  `&[u8]` (the R2 workstream's batch form); the staged download is
  already capped at 64 MiB by the store, so the memory bound is the
  same. The second staged read + re-canonicalize before PUT is kept,
  as in Bun.
- **Ingest failures are a typed enum**: Bun throws `IngestError` for
  worker-contract failures and rethrows R2/DB errors raw;
  `IngestFailure::{Ingest, R2, Db}` preserves that distinction with
  identical log text (`Display` delegates verbatim).

## (e) Issue #97 — conformance test added + result

Test added in `conformance/tests/clips.test.ts`, mirroring the
existing parallel distinct-label test in the same file:

> "concurrent same-label replaces all succeed (issue #97): five
> parallel replaces with the same label set" — five concurrent
> `POST /api/clips/:id/labels` with the SAME single label
> (`cork`/`typed`) on one clip → all five 200 with the same body,
> stored set exactly `[{ trick_name: "cork" }]`, no dupes.
> Marked `noCompare: true` (which replace lands last is racy) with a
> comment explaining why.

Fix: `POST /api/clips/:id/labels` locks the clip row
(`SELECT ... FROM clips c JOIN sources s ... WHERE c.id = $1::uuid
AND s.source_key_hash = $2 FOR UPDATE OF c`) inside the transaction
before the DELETE + INSERT, so concurrent replaces serialize instead
of colliding on `labels_clip_trick_uniq`. (The batch path's clip
upsert already holds the row lock for the transaction.) The Rust unit
test `concurrent_same_label_replaces_all_succeed` in `clips.rs`
pins the same behaviour at the SQL level against a scratch database
(skipped with a clear message when no local Postgres is reachable).

Result: **passes on Rust, fails on Bun.** Rust: all five concurrent
replaces answer 200 with the same body, stored set exactly
`[{ trick_name: "cork" }]`. Bun: the losers answer 500
(`Expected: 200, Received: 500` in the conformance run) — the test
pins the bug. The Rust unit test
`concurrent_same_label_replaces_all_succeed` in `clips.rs` pins the
same behaviour at the SQL level against a scratch database (skipped
with a clear message when no local Postgres is reachable).

## Verification (contrib workstream — run in the worktree)

- `cargo clippy --all-targets -- -D warnings` — **clean** (cargo 1.97.0).
- `cargo test` — **108 lib + 3 passed, 0 failed**. Unit tests:
  validators + region 31-code matrix (`validate.rs`, `region.rs`),
  candidate-HMAC golden values + cursor round-trip (`labels.rs`),
  the #97 lock behaviour (`clips.rs`), and the ingest worker happy
  path + failure contract (`worker.rs`, stub store + scratch DB).
- `rustfmt --check` — clean on this workstream's files. (The base
  tree has a pre-existing `src/bin/healthcheck.rs` formatting diff;
  untouched.)
- Conformance, Rust target (`bun run test:conformance:rust --` the
  seven files) — **59 pass / 22 fail, 81 tests**. Per file: consent
  9/9, sources 15/15, clips 21/21 (including the #97 test), labels
  10/10, reports 4/4, ingest 0/17, ratelimit 0/5.
- Conformance, Bun target (same seven files) — **80 pass / 1 fail**:
  the only failure is the new #97 test (losers answer 500), proving
  it pins the bug; the Bun server is otherwise untouched.

### The 22 Rust failures are all missing other-builder routes

No contrib behaviour is implicated; each fails in setup or on a route
this workstream does not own. Do not implement these routes here.

- All 17 `ingest` tests + `ratelimit > per-user 60/min is shared
  across consent, reports, and sources` fail in setup: they sign in
  through `POST /auth/apple` (`conformance/harness/apple.ts`),
  which answers 404 — the auth builder's route is not wired in this
  worktree. The ingest worker itself is verified instead by the
  `ingest_worker_happy_path_and_failure_contract` unit test
  (`worker.rs`): poll ingests the staged fixture (digest recorded,
  canonical PUT byte-identical to `canon-small.bin`, staged deleted,
  non-matching keys ignored), and checksum-mismatch / non-gzip /
  unknown-source fail with the exact `IngestError` reasons.
- `ratelimit > sign-in and notifications share the 10/min IP bucket`
  exercises `POST /api/auth/apple` + notifications (auth builder).
- `ratelimit > public GETs share the 30/min IP bucket across
  taxonomy, stats, and models` and `ratelimit > one public-GET
  bucket hit in parallel` exercise `GET /api/taxonomy/current`,
  `/api/stats`, `/api/models/current` (other builders).
- `ratelimit > admin 60/min per IP refuses the 61st` exercises
  `/api/admin/*` (auth/admin builder).

### Two type bugs found by verification (fixed in this workstream)

- `require_consent` bound `&u32` (`config.current_disclosure_version`)
  to an INTEGER column — tokio-postgres answered `WrongType` and
  every consented request 500'd. Fixed by casting to `i32`
  (`contrib/mod.rs`).
- The export `DECLARE` bound `&str` to `$1::timestamptz` — same
  `WrongType` 500. Fixed with `$1::text::timestamptz` in the SQL
  (`contrib/labels.rs`); `-infinity` still parses as the default
  cursor.
- Both fixes exposed the underlying gap: without
  `tokio-postgres`'s `with-uuid-1` feature no UUID value can bind to
  a `uuid` parameter at all (see §(a)). This workstream's code binds
  parsed `uuid::Uuid` values everywhere a uuid parameter is used;
  the foundation's `authenticate_client` slide-expiry UPDATE had the
  same latent `&str`-to-uuid bug and is fixed the same way in
  `contrib/mod.rs` (it only fires for sessions older than a day).
---

# Integration note — Rust pipeline/admin slice (PR 2)

Self-contained Rust modules porting `src/pipeline.ts`, `src/models.ts`,
`src/quarantine.ts`, `src/taxonomy.ts`, `src/stats.ts`, `src/admin.ts`,
`src/holdout.ts`, `src/moderation.ts`, `src/slots.ts`, `src/pack.ts`,
`src/contrib/purge.ts`, `src/heavy-jobs.ts`, and the retention job in
`src/index.ts`. They live under `src/server-rust/src/pipeline/` and use
only the foundation's `AppState` / `Request` / `Response<Body>` /
`ApiError` / `DbPool` / `read_json_body` / `body_cap_for` surface plus
the R2 client's public API — no other server types. The coordinator
merges them by applying §a–§e below; nothing else in the tree changes.

## Files created

```
src/server-rust/src/pipeline/mod.rs        # module decls + shared helpers
                                            # (db_error, checkout, r2_client,
                                            # json_response_headers, NO_STORE,
                                            # is_video_id, normalize_name,
                                            # query_param, run_handler)
src/server-rust/src/pipeline/pipeline.rs   # pipeline-key auth (pipeline.ts)
src/server-rust/src/pipeline/models.rs     # POST /api/models,
                                            # POST /api/models/training-sources,
                                            # GET /api/models/current,
                                            # purge_stale_training_source_pages
src/server-rust/src/pipeline/quarantine.rs # POST /api/quarantine, release, purge
src/server-rust/src/pipeline/taxonomy.rs   # GET /api/taxonomy/current
src/server-rust/src/pipeline/stats.rs      # GET /api/stats
src/server-rust/src/pipeline/admin.rs      # GET /api/admin/sources, holdout
                                            # PUT/DELETE, GET pose, synonyms,
                                            # POST merges; AdminAuthenticator
                                            # trait + DbAdminAuthenticator
src/server-rust/src/pipeline/holdout.rs    # set_holdout (holdout.ts)
src/server-rust/src/pipeline/moderation.rs # attributed_account, set_blocked
src/server-rust/src/pipeline/slots.rs      # Slots (heavy-jobs.ts)
src/server-rust/src/pipeline/pack.rs       # doc-only: cargo build replaces
                                            # Bun.build; no Rust equivalent
src/server-rust/src/pipeline/retention.rs  # retention job + loop
```

No Bun source, conformance test, or other directory was touched. The
temporary local wiring used to verify this slice (`pub mod pipeline;`
in `lib.rs`, the routes in `server.rs`, the `admin_authenticator`
field, the retention start/stop) was reverted before commit; apply
§b–§e to re-create it.

## (a) Cargo.toml dependency lines to add

None. Every crate this slice uses is already a dependency:
`subtle` (constant-time pipeline-key compare), `base64`, `sha2`,
`url`, `chrono`, `futures` (`StreamExt` for the pose stream),
`serde` / `serde_json`, `http`, `http-body-util` (`BodyExt`), `bytes`,
`tokio`, `deadpool-postgres`, `tokio-postgres`. No version changes.

## (b) lib.rs line

```rust
pub mod pipeline;
```

in alphabetical order, after `pub mod ingest;` (the crate order is
`config, db, errors, ingest, pipeline, r2, ratelimit, server,
static_files`). The submodule file is `pipeline/pipeline.rs`, the
same name as its parent module, so `pipeline/mod.rs` carries
`#[allow(clippy::module_inception)]` on that one declaration — the
name mirrors `src/pipeline.ts` deliberately.

## (c) routes() entries for server.rs

Add `use crate::pipeline::{admin, models, quarantine, stats, taxonomy};`
at the top of `routes()` (or the equivalent import) and these entries
(the holdout PUT/DELETE share one handler with a `bool`):

```rust
Route { method: Method::GET, pattern: &["api", "taxonomy", "current"],
        handler: handler(|state, request| async move {
            taxonomy::handle_get_taxonomy_current(state, request).await }) },
Route { method: Method::GET, pattern: &["api", "models", "current"],
        handler: handler(|state, request| async move {
            models::handle_get_models_current(state, request).await }) },
Route { method: Method::GET, pattern: &["api", "stats"],
        handler: handler(|state, request| async move {
            stats::handle_get_stats(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "models"],
        handler: handler(|state, request| async move {
            models::handle_post_models(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "models", "training-sources"],
        handler: handler(|state, request| async move {
            models::handle_post_training_sources(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "quarantine"],
        handler: handler(|state, request| async move {
            quarantine::handle_post_quarantine(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "quarantine", ":id", "release"],
        handler: handler(|state, request| async move {
            quarantine::handle_release_quarantine(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "quarantine", ":id", "purge"],
        handler: handler(|state, request| async move {
            quarantine::handle_purge_quarantine(state, request).await }) },
Route { method: Method::GET, pattern: &["api", "admin", "sources"],
        handler: handler(|state, request| async move {
            admin::handle_list_admin_sources(state, request).await }) },
Route { method: Method::PUT, pattern: &["api", "admin", "sources", ":id", "holdout"],
        handler: handler(|state, request| async move {
            admin::handle_set_admin_holdout(state, request, true).await }) },
Route { method: Method::DELETE, pattern: &["api", "admin", "sources", ":id", "holdout"],
        handler: handler(|state, request| async move {
            admin::handle_set_admin_holdout(state, request, false).await }) },
Route { method: Method::GET, pattern: &["api", "admin", "sources", ":id", "pose"],
        handler: handler(|state, request| async move {
            admin::handle_get_admin_source_pose(state, request).await }) },
Route { method: Method::GET, pattern: &["api", "admin", "synonyms"],
        handler: handler(|state, request| async move {
            admin::handle_list_admin_synonyms(state, request).await }) },
Route { method: Method::POST, pattern: &["api", "admin", "merges"],
        handler: handler(|state, request| async move {
            admin::handle_post_admin_merge(state, request).await }) },
```

Pre-route rate limits already run in the server (60/min admin/auth,
30/min public) — no handler takes the per-user bucket; `limits.user`
is only used by contrib routes, none of which are in this slice.

## (d) Public API + retention start + SIGTERM

```rust
// pipeline.rs
pub fn authenticate_pipeline(state: &AppState, request: &Request) -> Option<Response<Body>>;
//   None when the request may proceed; else a 401 UNAUTHENTICATED with
//   `WWW-Authenticate: Bearer`. Constant-time compare against
//   config.turnip_pipeline_key. Also used by the CONTRIB builder for
//   GET /api/labels/export — one implementation, shared (see below).
pub fn bearer_token(header: &str) -> &str; // private; /^Bearer (\S+)$/i on the trimmed header

// models.rs
pub struct PublishInput { pub version: String, pub taxonomy_version: i32,
    pub r2_key: String, pub sha256: String, pub byte_size: Option<i64>,
    pub min_client_version: Option<String>, pub input_desc: serde_json::Value,
    pub output_desc: serde_json::Value, pub holdout_report_r2_key: Option<String>,
    pub training_run_id: Option<String>, pub val_metrics: serde_json::Value,
    pub name_metrics: serde_json::Value, pub training_source_ids: Vec<String> }
pub const MAX_SOURCE_IDS_PER_REQUEST: usize = 1000;
pub const MAX_PUBLISH_BODY_BYTES: usize = 128 * 1024;
pub fn validate_publish_input(body: &serde_json::Value) -> Result<PublishInput, String>;
pub async fn handle_post_models(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_post_training_sources(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_get_models_current(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn purge_stale_training_source_pages(pool: &DbPool) -> Result<u64, ApiError>;
//   Deletes pages with staged_at older than 1 day. Called by retention.

// quarantine.rs
pub async fn handle_post_quarantine(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_release_quarantine(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_purge_quarantine(state: Arc<AppState>, request: Request) -> Response<Body>;

// taxonomy.rs
pub struct TaxonomyRow { pub raw: String, pub canonical: String, pub taxonomy_version: i32 }
pub struct VocabularyEntry { pub canonical: String, pub aliases: Vec<String> }
pub fn build_vocabulary(rows: &[TaxonomyRow]) -> Vec<VocabularyEntry>;
pub async fn handle_get_taxonomy_current(state: Arc<AppState>, request: Request) -> Response<Body>;

// stats.rs
pub const WINDOW_DAYS: i32 = 90;
pub const STATS_COUNT_STEP: i64 = 5;
pub fn coarsen(count: i64) -> i64; // rounds down to a multiple of 5
pub struct DayCount { pub date: String, pub count: i64 }
pub async fn handle_get_stats(state: Arc<AppState>, request: Request) -> Response<Body>;

// admin.rs
pub struct AdminSession { pub id: i64, pub username: Option<String>, pub role: Option<String> }
pub trait AdminAuthenticator: Send + Sync {
    fn authenticate_admin<'a>(&'a self, state: &'a AppState, request: &'a Request)
        -> Pin<Box<dyn Future<Output = Result<AdminSession, Response<Body>>> + Send + 'a>>;
}
pub struct DbAdminAuthenticator; // the DB-only half; see §e
pub async fn require_admin(state: &Arc<AppState>, request: &Request)
    -> Result<AdminSession, Response<Body>>;
pub async fn handle_list_admin_sources(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn handle_set_admin_holdout(state: Arc<AppState>, request: Request, holdout: bool) -> Response<Body>;
pub async fn handle_get_admin_source_pose(state: Arc<AppState>, request: Request) -> Response<Body>;
pub async fn list_synonym_candidates(pool: &DbPool, min: i64, limit: Option<i64>)
    -> Result<Vec<SynonymCandidate>, ApiError>;
pub async fn handle_list_admin_synonyms(state: Arc<AppState>, request: Request) -> Response<Body>;
pub fn read_merge_names(name: Option<&serde_json::Value>, same_as: Option<&serde_json::Value>)
    -> Option<(String, String)>;
pub async fn merge_labels(pool: &DbPool, name: &str, into: &str) -> Result<MergeOutcome, ApiError>;
pub async fn handle_post_admin_merge(state: Arc<AppState>, request: Request) -> Response<Body>;

// holdout.rs / moderation.rs
pub enum HoldoutOutcome { Changed, Unchanged, Unknown }
pub async fn set_holdout(pool: &DbPool, source_id: &str, holdout: bool) -> Result<HoldoutOutcome, ApiError>;
pub enum BlockedOutcome { Changed, Unchanged, Unknown }
pub async fn attributed_account(pool: &DbPool, source_id: &str) -> Result<Option<String>, ApiError>;
pub async fn set_blocked(pool: &DbPool, account_hash: &str, blocked: bool) -> Result<BlockedOutcome, ApiError>;

// slots.rs
pub struct Slots; pub struct SlotsFullError;
impl Slots {
    pub fn new(max_concurrent: usize, max_waiting: usize) -> Self;
    pub async fn run<T, F, Fut>(&self, task: F) -> Result<T, SlotsFullError>
        where F: FnOnce() -> Fut, Fut: Future<Output = T> + Send;
}
pub static HEAVY_JOBS: Slots; // Slots::new(1, usize::MAX)

// retention.rs
pub const DISCLOSURE_CANDIDATE_TTL_DAYS: i32 = 30;
pub const ADMIN_SESSION_GRACE_MONTHS: i32 = 1;
pub async fn purge_expired_attribution(pool: &DbPool) -> Result<(), ApiError>;
pub async fn purge_expired_admin_sessions(pool: &DbPool) -> Result<u64, ApiError>;
pub type IdleAccountsOutcome = Result<(u32, u32), ApiError>;
pub trait IdleAccountDeleter: Send + Sync {
    fn delete_idle_accounts<'a>(&'a self, state: &'a AppState)
        -> Pin<Box<dyn Future<Output = IdleAccountsOutcome> + Send + 'a>>;
}
pub async fn run_retention_once(state: &Arc<AppState>, idle: Option<&dyn IdleAccountDeleter>);
pub fn repeat_delay_ms(retention_interval_ms: u64) -> Option<std::time::Duration>;
pub struct RetentionHandle; impl RetentionHandle { pub fn stop(self); }
pub fn start_retention_loop(state: Arc<AppState>, idle: Option<Arc<dyn IdleAccountDeleter>>) -> RetentionHandle;

// mod.rs (shared helpers)
pub fn db_error(error: tokio_postgres::Error) -> ApiError; // logs to stderr, then 500
pub async fn checkout(pool: &DbPool) -> Result<PgClient, ApiError>;
pub fn r2_client(state: &AppState) -> R2Client; // from state.config.r2 + state.http_client
pub fn json_response_headers(status: http::StatusCode, value: serde_json::Value,
                             headers: &[(&'static str, &str)]) -> Response<Body>;
pub const NO_STORE: (&str, &str); // ("cache-control", "no-store")
pub fn is_video_id(s: &str) -> bool;
pub fn normalize_name(name: &str) -> String;
pub fn query_param(request: &Request, name: &str) -> Option<String>;
pub async fn run_handler<Fut>(future: Fut) -> Response<Body>
    where Fut: Future<Output = Result<Response<Body>, ApiError>>;
```

### Retention start + SIGTERM (in `run()`, `server.rs`)

Bun awaits the retention run before listening (`src/index.ts`), then
repeats on a timer. Mirror that order exactly:

```rust
// After the AppState is built, before binding the listener:
crate::pipeline::retention::run_retention_once(&state, None).await;
let retention = crate::pipeline::retention::start_retention_loop(Arc::clone(&state), None);
// …bind + serve…
// In the SIGTERM shutdown path, before dropping the state:
retention.stop();
```

`run_retention_once` never fails the boot: every step catches its own
error, logs it (`retention purge failed: …`, `admin session purge
failed: …`, `training-source page purge failed: …`, `idle-account
deletion failed: …`), and the next run retries. `start_retention_loop`
re-schedules with `tokio::time::sleep` after each run settles (never
`setInterval`: a run longer than the interval must not overlap the
next). `repeat_delay_ms`: `0` disables the repeat only (the startup
run still happens); values above `2147483647` fall back to the
`3600000` ms default; otherwise the configured interval. The `idle`
argument is `None` until the auth builder supplies its deleter (see
§e); with `None` the idle-account step is skipped, not failed.

## (e) Seam to the auth builder's admin-session lookup

Add this field to `AppState` in `server.rs`:

```rust
pub admin_authenticator: Arc<dyn crate::pipeline::AdminAuthenticator>,
```

and construct it in `run()` as:

```rust
admin_authenticator: Arc::new(crate::pipeline::admin::DbAdminAuthenticator),
```

`DbAdminAuthenticator` (shipped here, in `pipeline/admin.rs`)
implements the full DB-only half of Bun `authenticateAdmin`
(`src/auth/admin.ts`): 404 when `config.admin_auth` is `None`; 403
for non-GET/HEAD writes whose `Origin` differs from the farm origin
(from `AUTH_REDIRECT_URI` via `url[..Position::BeforePath]`); 401 +
`Cache-Control: no-store` for a missing/malformed
(`^[A-Za-z0-9_-]{43}$`)/unknown/expired/non-admin session; on
recheck-due it behaves as Bun's `Unavailable` branch (null refresh
token → delete the session + 401; fresh + admin → pass; else 503
`AUTH_UNAVAILABLE`). The auth builder's full implementation — the
one that actually refreshes through the auth service — replaces it
by implementing `AdminAuthenticator` (signature above) and changing
the one construction line in `run()` to its type. `require_admin`
delegates to `state.admin_authenticator` only; there is no fallback
branch to update.

`AdminSession` is the session a handler needs: `{ id: i64,
username: Option<String>, role: Option<String> }`.

The same trait pattern covers the idle-account step:
`IdleAccountDeleter` (signature above) is the auth builder's
`deleteIdleAccounts` (`src/auth/account.ts`) — Apple revocation,
refresh-token decryption, candidate-key HMAC. Pass
`Some(Arc::new(...))` to `run_retention_once` /
`start_retention_loop` once it exists; until then pass `None`.

`pipeline::test_state` (`mod.rs`, `#[cfg(test)]`) builds an
`AppState` for unit tests and already sets
`admin_authenticator: Arc::new(DbAdminAuthenticator)` — the field
addition covers it.

## Shared with the contrib builder

`pipeline::authenticate_pipeline` is the one pipeline-key
implementation. The contrib builder's `GET /api/labels/export` calls
it the same way `handle_post_models` does (401 + `WWW-Authenticate:
Bearer` when it returns `Some`). Do not duplicate the helper.

## Deliberate divergences from the Bun code (all behaviour-preserving)

- **Pose streaming buffers, then sends** (`admin.rs`,
  `handle_get_admin_source_pose`). The foundation's body type
  (`Body = UnsyncBoxBody<Bytes, Infallible>`) cannot carry a stream
  error, so the capped R2 stream (≤64 MiB, admin-only) is collected
  first and sent as a single-chunk `StreamBody`: success is 200,
  `application/gzip`, `nosniff`, `no-store`, chunked (no
  Content-Length). Over-cap (or another mid-stream error) answers 200
  with `Content-Length = collected.len() + 1`, so the body ends early
  and the client read fails after at most one chunk past 64 MiB —
  the pinned behaviour (the cap is raised by the response stream, not
  by `getStream`). Declared-length over-cap is still 422
  `BLOB_TOO_LARGE` before responding; a missing blob is 422
  `BLOB_MISSING` ("not in storage"); a null sha256 is 422
  `BLOB_MISSING` ("not ingested yet"). Verified by the
  admin-sources pose over-cap conformance test.
- **Model publish consumes every staged page for the version**
  (pinned deviation): `DELETE FROM model_training_source_pages WHERE
  model_version = $1` — all pages for the version, not only the
  sha256-matching ones.
- **Model descriptors/metrics are stored as jsonb strings**
  (`models.rs`, `json_string`). Bun writes
  `${JSON.stringify(v)}::jsonb`; bun:sql sends a string template
  value JSON-encoded, so the column holds a jsonb STRING of the JSON
  text, not the object — `input_desc` reads back as the string
  `{"keypoints":17}`. The Rust code double-encodes through
  `::text::jsonb` to store the identical value. (Verified empirically
  against bun:sql: `${s}::jsonb` stores a string, `${s}::text::jsonb`
  stores the parsed value.)
- **Quarantine metrics is the opposite cast** (`quarantine.rs`): Bun
  writes `${metricsJson}::text::jsonb`, so null metrics is the jsonb
  value `null` (`metrics::text` reads back as `"null"`), not SQL NULL,
  and object metrics is the jsonb object. The Rust code binds the
  plain JSON text through `::text::jsonb`.
- **tokio-postgres binding rules** (found the hard way; each is
  pinned by a conformance failure before the fix):
  - A `String` does not encode as jsonb or timestamptz even through
    a `::jsonb` / `::timestamptz` cast — the cast sets the expected
    type and the Rust type must encode as it. Bind JSON as text
    through `::text::jsonb`, and timestamps as text through
    `::text::timestamptz` (the admin-sources cursor binds the
    Postgres-formatted string this way; the first page's `"infinity"`
    casts to Postgres' infinite timestamp).
  - `INTERVAL '1 day' * $n` infers the parameter as float8 (the only
    `interval * <n>` operator) — bind an `f64` (stats' 90-day span).
    `make_interval(days => $n)` takes an int — bind an `i32`
    (retention's 30-day TTL). An interval literal belongs in the SQL,
    not a parameter: tokio-postgres has no interval type, so a bound
    `&str` is rejected (stale training-source-page purge uses
    `INTERVAL '1 day'` inline).
  - `LIMIT $n` infers int8 — bind an `i64` (synonym `LIMIT`, admin
    page `LIMIT`). `HAVING count(...) >= $n` infers int8 — the
    synonym `min` is an `i64`. `max(taxonomy_version) + 1` is
    INTEGER, not bigint — read it as `Option<i32>` (merges).
  - `COUNT(*)::int` / `count(...)::int` read back as `i32`;
    `max(taxonomy_version)+1` as above.
- **`db_error` logs to stderr** (`mod.rs`): a 500 with no log line is
  undebuggable in production, so every database error is printed
  before mapping to `ApiError::internal()` — the same style as the
  retention step failures.
- **No per-user rate bucket** in this slice: `limits.user` is only
  taken by contrib routes (clips/sources/consent/labels).
- **Idle-account deletion is a seam, not an implementation** (see
  §e): it needs the auth builder's Apple revocation, refresh-token
  decryption, and candidate-key HMAC.

## Verification (all run in this worktree, with the §b–§e wiring applied temporarily)

- `cargo clippy --all-targets -- -D warnings` — clean.
- `cargo test` — **107 passed, 0 failed** (lib) + 3 passed (other
  targets). Unit tests cover the model-publish validation matrix and
  source-id dedupe, the stats coarsening + 90-day window, the
  retention interval parsing (`0` → no repeat, over-cap →
  default), the pipeline bearer-token parsing, the slots FIFO cap,
  the admin cursor round-trip, and the merge-name validation.
- `bun run test:conformance:rust -- tests/models.test.ts
  tests/quarantine.test.ts tests/taxonomy.test.ts tests/stats.test.ts
  tests/admin-sources.test.ts tests/retention.test.ts tests/schema.test.ts`
  — **61 pass, 4 fail**, all four failing only on another builder's
  missing route (see below). `bun run test:conformance:bun` on the
  same files — **65 pass, 0 fail**.
- The four Rust failures, all cross-builder (do not implement them
  here):
  - `admin sources > PUT/DELETE /api/admin/sources/:id/holdout > PUT
    sets holdout, DELETE clears it; changed is false the second time;
    updated_at moves` — the test takes an export cursor via
    `GET /api/labels/export` (contrib builder) before the PUT; the
    route 404s so `next_cursor` is undefined. The PUT handler itself
    is untested by this failure.
  - `retention > an idle account is deleted with its sources and its
    Apple refresh token is revoked`, `retention > an idle account
    survives when the Apple revoke fails, and is deleted once it
    succeeds`, `retention > an account idle 23 months survives` —
    all three fail in test setup: the harness `signIn` helper gets
    404 from the auth builder's Apple sign-in route, which does not
    exist in this worktree yet.
