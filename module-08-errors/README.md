# Module 08 - Error Handling

## What You'll Learn

- ONE `AppError` enum for the whole module, converted by a single
  `impl IntoResponse` — `Ok`/`Err` becomes the entire HTTP story
- `thiserror` derive for the enum (`#[derive(Error)]`, `#[error("...")]`)
- RFC 9457-style problem JSON: `{ type, title, status, detail }` with
  `application/problem+json`
- `?` plumbing: errors as typed values riding to the response bridge
- `anyhow` for "fail hard, always 500" paths (`bail!`, `.context()`, the
  wrapper-struct pattern)
- Customizing extractor rejections with axum-extra's `WithRejection`
- The global 404 via `.fallback(...)` through the same error type
- Catching tower service errors: `TimeoutLayer` + `HandleErrorLayer`, and
  the layer-order rule (`HandleErrorLayer` added LAST = outermost = catches)
- More `From` conversions: `ParseIntError`, `io::Error`, `PathRejection`, `QueryRejection`
- Quick styles: `Result<_, (StatusCode, &str)>` and `ErrorResponse` with mixed `?`
- Panics become 500 problems with `CatchPanicLayer` (tower-http)
- One place to log errors: a middleware reading an `ErrorInfo` marker the error left in the response extensions
- **Build your own:** a struct-style `ApiError` (status + stable code + message),
  a custom `ApiJson<T>` extractor whose rejection is your error, and your own `Result` aliases

## Prerequisites

- Module 03 (tuples), Module 04 (fallback), Module 05 (extractors/rejections)

## How to Run

```bash
cargo run -p module-08-errors
```

This module listens on **http://127.0.0.1:3008** (set `AXUM_PORT` to change it).

Run the tests (no server needed):

```bash
cargo test -p module-08-errors
```

## Endpoints

| Method | Path | Status | Purpose |
|--------|------|--------|---------|
| GET | `/` | 200 | JSON dashboard |
| GET | `/notes/{id}` | 200 / 404 | `?` flow: misses are `Err(AppError::NotFound)` |
| POST | `/divide` | 200 / 400 | Domain rule as `Err(BadRequest)` (problem JSON) |
| POST | `/give-up` | 200 / 500 | anyhow: `bail!` + `.context()`, wrapper -> 500 |
| POST | `/strict-echo` | 200 / 422 | `WithRejection<Json<T>, AppError>` — problem not text |
| GET | `/slow` | 504 | 1s `TimeoutLayer` caught by `HandleErrorLayer` |
| ANY | `/whatever` (anything) | 404 | Global fallback -> problem naming the missing route |
| DELETE | `/` (wrong method) | 405 | `method_not_allowed_fallback` -> problem |
| GET | `/parse/{text}` | 200 / 400 | `From<ParseIntError>` |
| GET | `/read-file/{name}` | 400 / 404 | `From<io::Error>` mapped by kind |
| GET | `/typed-id/{id}` | 200 / 400 | `WithRejection<Path<u32>, AppError>` |
| GET | `/limit?n=..` | 200 / 400 | `WithRejection<Query<..>, AppError>` |
| GET | `/quick-error` | 418 | `Result<_, (StatusCode, &str)>` — minimal style |
| GET | `/error-response` | 400 | `ErrorResponse` and `?` on mixed error types |
| GET | `/panic` | 500 | `CatchPanicLayer` -> problem JSON |
| GET | `/custom/orders/{id}` | 200 / 400 / 404 / 409 | Struct-style `ApiError` with stable `code` |
| POST | `/custom/body` | 200 / 4xx | `ApiJson<T>`: custom extractor, custom rejection |

## Key Concepts

```rust
// 1. The enum — variants carry data, statuses are METHODS, not if/else:
#[derive(Error, Debug)]
enum AppError {
    #[error("resource {0} not found")] NotFound(u64),
    #[error("bad request: {0}")]       BadRequest(String),
    #[error("request body rejected: {0}")] BodyRejected(String),
    #[error("request timed out")]      TimedOut,
    #[error("internal error")]         Internal,
}
// 2. ONE IntoResponse impl -> every Err becomes problem+json.
type ApiResult<T> = Result<T, AppError>;
// 3. Handlers speak Rust, not HTTP:
async fn read_note(Path(id): Path<u64>) -> ApiResult<Json<Note>> {
    let note = load_note(id)?;   // `?` = "send the Err to the bridge"
    Ok(Json(note))
}
```

### Build your own error flavor

```rust
struct ApiError { status: StatusCode, code: &'static str, message: String }

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self { /* .. */ }
    fn not_found(what: &str) -> Self { Self::new(StatusCode::NOT_FOUND, "not_found", format!("{what} was not found")) }
}
impl IntoResponse for ApiError { /* (status, Json({code, message})) */ }
```

Enum (`AppError`) = closed set of failures, status by `match`. Struct (`ApiError`) = flexible
call sites, a `code` front-ends can `switch` on. Pick one per API and stay consistent.

### Build your own rejection-aware extractor

```rust
struct ApiJson<T>(T);
impl<S, T> FromRequest<S> for ApiJson<T>
where Json<T>: FromRequest<S, Rejection = JsonRejection>, S: Send + Sync
{
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state).await
            .map(|Json(v)| ApiJson(v))
            .map_err(|r| ApiError::new(r.status(), "invalid_json", r.body_text()))
    }
}
```

### Log errors in one place

`AppError::into_response` stores `ErrorInfo { status, message }` in the response extensions;
the `log_errors` middleware (added as the OUTERMOST layer) reads it and prints one line.
Handlers never log.

The anyhow twin:

```rust
struct AnyhowError(anyhow::Error);
impl From<anyhow::Error> for AnyhowError { ... }   // `?` conversion hook
impl IntoResponse for AnyhowError { /* always 500 + log */ }
```

Layer order for service errors (verified against axum's own middleware
docs — each new layer wraps all previous layers, so the LAST added is the
OUTERMOST and sees inner errors first):

```rust
get(slow_handler)
    .layer(TimeoutLayer::new(Duration::from_secs(1)))   // inner: produces Elapsed
    .layer(HandleErrorLayer::new(timeout_problem))      // outer: catches it
```

## Working Examples

- AppErrorBridge — `enum AppError` + `impl IntoResponse` + `ApiResult`
- NotesFlow — `/notes/{id}` with `load_note` + `?`
- DomainReject — `/divide`
- AnyhowEscape — `/give-up` (`dangerous_math` core + wrapper edge)
- StrictEcho — `/strict-echo` with the `From<JsonRejection>` bridge
- HandledTimeout — `/slow` with `TimeoutLayer`/`HandleErrorLayer`
- GlobalFallback — anything else -> 404 problem
- MoreConversions — `/parse/{text}`, `/read-file/{name}`, `/typed-id/{id}`, `/limit`
- QuickStyles — `/quick-error`, `/error-response`
- PanicAndLogging — `/panic` + the `log_errors` middleware
- CustomErrors — `/custom/orders/{id}`, `/custom/body`

## Try It

```bash
BASE=http://127.0.0.1:3008

curl -s  $BASE/notes/1                                   # 200 JSON
curl -si $BASE/notes/0                                   # 404 problem+json
curl -si -X POST -H 'content-type: application/json' \
     -d '{"a":10,"b":2}' $BASE/divide                    # 200 ratio
curl -si -X POST -H 'content-type: application/json' \
     -d '{"a":10,"b":0}' $BASE/divide                    # 400 problem
curl -si -X POST -H 'content-type: application/json' \
     -d '{"a":1,"b":2}'  $BASE/give-up                   # 200 {"sum":3}
curl -si -X POST -H 'content-type: application/json' \
     -d '{"a":1,"b":-2}' $BASE/give-up                   # 500 (bail!) + log
curl -si -X POST -H 'content-type: application/json' \
     -d '{"a":9223372036854775807,"b":1}' $BASE/give-up  # 500 (context + log)
curl -si -X POST -H 'content-type: application/json' \
     -d '{"echo":"hi"}'  $BASE/strict-echo               # 200
curl -si -X POST -H 'content-type: application/json' \
     -d '{"wrong":"x"}'  $BASE/strict-echo               # 422 problem
curl -si -X POST -d 'echo=hi'       $BASE/strict-echo    # 422 problem (wrong type)
curl -si $BASE/slow                                      # 504 problem in ~1s
curl -si $BASE/whatever                                  # 404 problem naming /whatever
curl -si -X DELETE $BASE/                                # 405 problem (wrong method)
curl -si $BASE/parse/abc && curl -s $BASE/parse/21       # 400 / 42
curl -si $BASE/read-file/notes.txt                       # 404 (io NotFound mapped)
curl -si $BASE/typed-id/abc                              # 400 problem, not plain text
curl -si "$BASE/limit?n=500"                             # 400 from the handler rule
curl -si $BASE/limit                                     # 400 missing query field
curl -si $BASE/quick-error                               # 418 plain text
curl -si $BASE/error-response                            # 400 problem via ErrorResponse
curl -si $BASE/panic                                     # 500 problem; see the server log
curl -si $BASE/custom/orders/13                          # 409 {"code":"order_locked",..}
curl -si $BASE/custom/orders/99                          # 404 {"code":"not_found",..}
curl -si -X POST -H 'content-type: application/json' -d '{bad' $BASE/custom/body   # invalid_json
```

The server console prints one `[error] METHOD /path -> status (message)` line per failed request.


## Common Mistakes

- Adding `HandleErrorLayer` BEFORE `TimeoutLayer` (added first = inner) —
  the timeout then escapes the converter and kills the connection. Outer
  must be the added-LAST layer.
- Returning anyhow::Error from a handler directly — it is not
  `IntoResponse`; wrap it (struct + From + IntoResponse) like Lesson 3.
- `bail!` inside a handler whose Result error type is the WRAPPER — bail!
  literally returns `Err(anyhow!(..))` and the compiler will refuse; keep
  bail/`?` in a plain `anyhow::Result` core, convert at the edge.
- Letting `Internal`-style variants echo raw strings to clients — leak
  surface; the enum's `detail` is the only thing the caller may see.
- Drowning in one-problem-per-variant — the four problems here (missing /
  invalid / timed out / broke) are all a REST handler needs most days.

- Letting a handler `panic!` for expected failures (empty list, bad input) — panics are bugs;
  `CatchPanicLayer` is a safety net, not a control-flow tool.
- Putting the logging middleware INSIDE `CatchPanicLayer` — it would never see the 500 the catcher builds.
- Mapping every `io::Error` to 404 — map by `ErrorKind` and treat the rest as 500 (and never leak the OS message).

## Exercises

1. Give `AppError` a `TooManyRequests` variant (429) and make a route
   return it on every second call (static `AtomicUsize` counter suffice).
2. Add a `Keyed` problem `type` for `/divide` when `a` is negative, mapping
   to a NEW variant without reusing `BadRequest` — then argue (in comments)
   whether that split helps clients.
3. Make `timeout_problem` also catch a hypothetical `Err` from a service
   that answers `{ "late": true }` after 2s — probe your understanding of
   `downcast_ref` ordering with a second timeout of 2s on the same route.
4. Convert Module 07's `/todos` limit path to return
   `AppError::BadRequest("limit reached")` and curl the new problem body.
5. Log every AppError in one place: extend `into_response` with an
   `eprintln!` gated to 5xx statuses — measure that 4xx never logs.

Previous: [Module 07](../module-07-state)

Next: Module 09 - Validation and Custom Extractors (coming soon — published with its video)
