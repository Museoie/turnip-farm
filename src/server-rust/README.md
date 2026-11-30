# The Rust server

The farm's backend in Rust, serving the same HTTP API, against the same
PostgreSQL schema, as the Bun backend in `src/`. The layout mirrors it
module for module:

| Rust | Bun |
| --- | --- |
| `config.rs` | `src/config.ts` + the interval parsers in `src/index.ts` |
| `errors.rs` | `src/errors.ts` |
| `db.rs` | the pool in `src/index.ts` (`new SQL(config.databaseUrl)`) |
| `ratelimit.rs` | `src/ratelimit.ts` |
| `server.rs` | `src/app.ts` + `src/index.ts` (startup, shutdown) |
| `static_files.rs` | the client serving in `src/app.ts` |
| `bin/healthcheck.rs` | the `HEALTHCHECK` in `Dockerfile` |

Build, lint and test with the pinned toolchain (`rust-toolchain.toml`):

```sh
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --bin turnip-farm-server   # target/debug/turnip-farm-server
```

## AppState

Every handler receives the same shared state:

```rust
pub struct AppState {
    pub config: Arc<Config>,          // validated env (config.rs)
    pub pool: DbPool,                 // deadpool-postgres pool; no migrations
    pub http_client: reqwest::Client, // rustls, system proxy (HTTPS_PROXY)
    pub limits: RateLimits,           // the four token buckets
    pub jwks_cache: RwLock<JwksCache>, // reserved for the auth builder
}
```

- `config` is validated once at startup; an invalid config exits 1 with
  `Invalid configuration:\n  - ...` listing every problem.
- `pool` is created lazily: building it opens no connections, so a server
  with an unreachable database still starts and answers `/healthz`. The
  server never runs migrations — the harness runs `dbmate migrate` before
  starting, and production runs it in the image's start command.
- `http_client` is built with the system proxy, so it honours
  `HTTPS_PROXY` (the conformance harness points it at a CONNECT proxy for
  Apple/R2/the auth service), and with the system roots, so it trusts the
  harness CA through `SSL_CERT_FILE`.
- `jwks_cache` is a slot the auth builder owns: it fetches and refreshes
  the Apple/admin JWKS into it; the foundation only reserves it so the
  cache is shared across requests.

## Adding a route

Add an entry to `routes()` in `server.rs`. A handler is an `async fn`
taking `Arc<AppState>` and a `Request`, answering with a `Response<Body>`:

```rust
Route {
    method: Method::POST,
    pattern: &["api", "sources", ":id", "pose"],
    handler: handler(|state, request| async move {
        let id = request.params["id"].clone();
        // ... use state.pool, state.http_client, state.limits ...
        ApiError::new(ErrorCode::NotFound, "Not found").into_response()
    }),
},
```

- The router matches `(method, path)` exactly: a wrong method on a known
  path is 404 in the API error shape (never 405), and HEAD on a GET route
  is 404.
- A pattern segment starting with `:` captures one path segment into
  `request.params`.
- `Request.body` is already read (capped at 1 MiB by the server — see
  below); parse it with `read_json_body(&request, body_cap_for(&method,
  &path))`, which is `readJsonObject` in `src/contrib/validate.ts`: over
  the route's cap is a 422 with `details.maxBytes`; anything that is not a
  JSON object is a 422 "body must be a JSON object".
- Handlers never return an error — convert failures to responses with
  `ApiError::into_response`, so an unexpected failure is a 500, never a
  dropped connection.

## Rate limits

The pre-route per-IP limits from `startServer` in `src/app.ts` run in the
server, before routing (and before any session lookup for the admin
bucket):

- `POST /api/auth/apple` and `POST /api/auth/apple/notifications` — the
  `ip` bucket, 10/min per IP.
- `GET /api/taxonomy/current`, `/api/models/current`, `/api/stats` — the
  `public_ip` bucket, 30/min per IP.
- Every `/api/admin/*` and `/auth/*` request, any method — the `admin_ip`
  bucket, 60/min per IP.
- `GET /healthz` is in no bucket.

A refused request answers 429 `RATE_LIMITED` with a `Retry-After` header.
The client IP is the socket peer, or X-Forwarded-For walked from the last
entry while the peer is trusted (loopback is always trusted); IPv6 is
keyed per /64 (see `ratelimit::client_address`).

The per-user bucket (`limits.user`, 60/min) is for the route handlers to
take once they know the user.

## Body caps

`Bun.serve`'s `maxRequestBodySize` is the largest route cap (1 MiB), so
the server reads every request body with that global cap first: a body
over 1 MiB never reaches the handler and answers a bare 413 — empty body,
`connection: close`, no farm error shape. Exactly 1 MiB reaches the
handler. Within the handler, `read_json_body` enforces the route's own
cap: 1 MiB on `POST /api/clips` and `POST /api/quarantine`, 128 KiB on
`POST /api/models*`, 64 KiB everywhere else — over it is a 422
`VALIDATION_ERROR` with `details.maxBytes`.

## Static files

`GET` for a non-API, non-auth path serves the built client from
`CLIENT_DIR` (an env var the Rust server reads; the Bun server derives it
from the bundle location), with an SPA fallback to `index.html` when
built, else 404. `/api/*` and `/auth/*` never fall through to the client.
No `Cache-Control` or `ETag` is set.

Pinned Bun behaviour, reproduced here: Bun normalizes `..` and `%2e%2e`
segments in the request target before the handler sees them, so
`/../package.json` answers like `/package.json` (the SPA shell) —
`server::normalize_path` does that normalization. Encoded-slash
(`/..%2f…`) and NUL (`/..%00…`) escapes DO reach the handler and answer
404 — `static_files::serve_client_file` fully percent-decodes the path,
so `%2f` becomes a real slash that can only escape the client directory,
and rejects NUL bytes.

## Startup and shutdown

`server::run()` loads the config, builds the pool and the HTTP client,
listens on `0.0.0.0:$PORT`, and logs `turnip-farm listening on
http://localhost:$PORT`. On SIGTERM it logs `turnip-farm shutting down`,
stops accepting connections, lets in-flight requests finish (hyper's
graceful shutdown closes idle keep-alive connections), closes the pool,
and exits 0.

Not started here, deliberately: the retention job and the ingest poller.
The route builders / integration wire them (they need the routes and the
stores to exist first).

## Environment

All of `src/config.ts`'s variables, plus the two intervals from
`src/index.ts` and `CLIENT_DIR` (Rust only). See `.env.example` and
`conformance-design.md` §4 for the full contract. The timer cap:
`INGEST_POLL_INTERVAL_MS` and `RETENTION_INTERVAL_MS` above 2147483647
fall back to their defaults (30000 / 3600000) instead of firing every
millisecond.
