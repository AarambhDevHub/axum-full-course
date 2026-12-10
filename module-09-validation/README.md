# Module 09 - Validation and Custom Extractors

## What You'll Learn

- Why `serde` is **not** validation (it accepts `age: 0` and `email: "lol"`) and why checks belong on the struct
- The `validator` crate: `#[derive(Validate)]` with `length`, `email`, `range`, `custom(function = ..)`, `nested`
- Custom extractors that **parse and validate in one step**: `ValidatedJson<T>`, `ValidatedQuery<T>`, `ValidatedForm<T>`
- Turning validation failures into one flat JSON shape keyed by field path (including nested fields)
- The `garde` crate as an alternative (every field needs a rule or `#[garde(skip)]`)
- The axum-macros derives: `#[derive(FromRequest)]`, `#[derive(FromRequestParts)]`, `#[derive(FromRef)]`
- `#[debug_handler]` for readable handler compile errors
- Body size limits with `DefaultBodyLimit` — global default and per-route overrides (413)
- Content negotiation on **input**: one extractor accepting JSON *or* form bodies
- `Cached<T>`: run an extractor once per request
- Reading a request body **twice** (buffer in middleware, hand it back)

## Prerequisites

- Modules 05 (extractors) and 08 (one error type for everything)

## How to Run

```bash
cargo run -p module-09-validation
cargo test -p module-09-validation        # 8 tests, no server needed
```

This module listens on **http://127.0.0.1:3009** (set `AXUM_PORT` to change it).

## Endpoints

| Method | Path | Status | What it shows |
|--------|------|--------|---------------|
| GET | `/` | 200 | Dashboard |
| POST | `/signup` | 201 / 422 / 4xx | `ValidatedJson<Signup>`: rules, nested `address`, custom password rule, `#[debug_handler]` |
| GET | `/search?q=..&page=..&per_page=..` | 200 / 400 / 422 | `ValidatedQuery<SearchQuery>` |
| POST | `/contact` | 200 / 422 | `ValidatedForm<Contact>` (urlencoded body) |
| POST | `/garde/signup` | 200 / 422 | Same idea with `garde` and `#[garde(dive)]` |
| POST | `/derive/json` | 200 / 4xx | `#[derive(FromRequest)]` wrapper `AppJson<T>` with `rejection(ApiError)` |
| GET | `/derive/lists/{id}?page=..` | 200 | `#[derive(FromRequestParts)]` bundle (Path + Query + HeaderMap) |
| GET | `/derive/state` | 200 | `#[derive(FromRef)]` sub-state + `#[from_ref(skip)]` |
| POST | `/limits/tiny` | 200 / 413 | `DefaultBodyLimit::max(8)` |
| POST | `/limits/normal` | 200 / 413 | Global default (1 KiB in this module) |
| POST | `/limits/big` | 200 / 413 | `DefaultBodyLimit::max(1 MiB)` |
| POST | `/either` | 200 / 415 / 4xx | `JsonOrForm<T>` custom extractor |
| GET | `/cached` | 200 | `Cached<ExpensiveLookup>` — asked twice, runs once |
| GET | `/uncached` | 200 | the same extractor without `Cached` — runs twice |
| POST | `/twice` | 200 | middleware buffers the body + fingerprints it; the handler reads it again |

Every failure is the same JSON:

```json
{ "error": "validation_failed", "fields": { "username": ["username must be 3-20 characters"], "address.zip": ["zip must be exactly 6 characters"] } }
{ "error": "invalid_json", "message": "Failed to parse the request body as JSON: ..." }
```

## Key Concepts

### Rules on the struct

```rust
#[derive(Deserialize, Validate)]
struct Signup {
    #[validate(length(min = 3, max = 20, message = "username must be 3-20 characters"))]
    username: String,
    #[validate(email(message = "email is not valid"))]
    email: String,
    #[validate(range(min = 18, max = 120))]
    age: u8,
    #[validate(custom(function = "strong_password"))]
    password: String,
    #[validate(nested)]
    address: Address,
}
```

### Build your own validating extractor

```rust
struct ValidatedJson<T>(T);

impl<S, T> FromRequest<S> for ValidatedJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Validate,
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = ApiError;                     // one error type for every failure

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<T>::from_request(request, state).await?;   // parse
        value.validate()?;                                                   // then validate
        Ok(ValidatedJson(value))
    }
}
```

Handlers that take `ValidatedJson<Signup>` **cannot run with invalid data** — *parse, don't validate*.
Because it delegates to `Json`, size limits and content-type checks still apply.
Use `FromRequestParts` (no body) for query-style extractors so they can sit in any argument position.

### Derive instead of hand-writing

```rust
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
struct AppJson<T>(T);                              // needs `From<JsonRejection> for ApiError`

#[derive(FromRequestParts)]
struct ListRequest {
    #[from_request(via(axum::extract::Path))] id: u32,
    #[from_request(via(Query))]               paging: PageParams,
    headers: HeaderMap,
}

#[derive(Clone, FromRef)]
struct AppState { config: Arc<Config>, #[from_ref(skip)] started: Arc<AtomicU64> }
```

- Derive when the extractor is "wrap another / bundle several"; hand-write when you have real logic.
- `validator` vs `garde`: `validator` = attribute rules, easy to start; `garde` = every field must
  declare a rule or `skip`, so forgetting one fails to compile.
- `DefaultBodyLimit` only affects extractors that **buffer** the body (`Bytes`, `String`, `Json`, `Form`).
  Axum's built-in default is 2 MB; a per-route layer overrides the global one. `DefaultBodyLimit::disable()` is dangerous.
- A body is a stream: read once, gone. To read it twice, `to_bytes` (with a cap!) then `Body::from(bytes)`.
- `Cached<T>` needs `T: Clone`; it stores the first result in the request extensions.

## Working Examples

- ValidatorRules — `/signup`, `/search`, `/contact`
- ValidatedExtractors — `ValidatedJson`, `ValidatedQuery`, `ValidatedForm`
- GardeAlternative — `/garde/signup`
- DeriveMacros — `/derive/json`, `/derive/lists/{id}`, `/derive/state`
- BodyLimits — `/limits/*`
- JsonOrForm — `/either`
- CachedExtractor — `/cached` vs `/uncached`
- ReadBodyTwice — `/twice`

## Try It

```bash
BASE=http://127.0.0.1:3009
JSON='content-type: application/json'

# valid -> 201
curl -si -X POST -H "$JSON" $BASE/signup -d '{"username":"asha","email":"asha@example.com","age":30,"password":"hunter2hunter","address":{"city":"Surat","zip":"395007"}}'

# everything wrong at once -> 422 listing every field, nested ones as address.city
curl -si -X POST -H "$JSON" $BASE/signup -d '{"username":"a","email":"nope","age":5,"password":"short","address":{"city":"S","zip":"1"}}'

curl -si -X POST -H "$JSON" $BASE/signup -d '{bad'                 # invalid_json
curl -si -X POST -H "$JSON" $BASE/signup -d '{"username":"asha"}'  # missing fields -> invalid_json (422)

curl -s  "$BASE/search?q=axum&page=2&per_page=10"
curl -si "$BASE/search?q="                                          # 422 q too short
curl -si "$BASE/search"                                             # 400 missing q

curl -si -X POST $BASE/contact -d 'name=Asha&email=asha@example.com&message=hello there my friend'
curl -si -X POST $BASE/contact -d 'name=A&email=x&message=hi'       # 422

curl -si -X POST -H "$JSON" $BASE/garde/signup -d '{"username":"asha","email":"asha@example.com","age":30,"address":{"city":"S","zip":"395007"},"newsletter":true}'

curl -s  -X POST -H "$JSON" $BASE/derive/json -d '{"title":"first note"}'
curl -si -X POST -H "$JSON" $BASE/derive/json -d '{bad'
curl -s  "$BASE/derive/lists/4?page=2&per_page=50"
curl -s  $BASE/derive/state

curl -si -X POST $BASE/limits/tiny   -d '123456789'                 # 413 (limit 8)
curl -si -X POST $BASE/limits/normal -d "$(head -c 2000 /dev/zero | tr '\0' x)"   # 413 (limit 1 KiB)
curl -si -X POST $BASE/limits/big    -d "$(head -c 2000 /dev/zero | tr '\0' x)"   # 200 (limit 1 MiB)

curl -s  -X POST -H "$JSON" $BASE/either -d '{"name":"Asha"}'
curl -s  -X POST $BASE/either -d 'name=Asha'
curl -si -X POST -H 'content-type: text/plain' $BASE/either -d 'Asha'   # 415

curl -s  $BASE/cached     # same_value: true
curl -s  $BASE/uncached   # same_value: false
curl -s  -X POST $BASE/twice -d 'hello body'
```

## Common Mistakes

- Treating `serde` success as "input is valid" — it only proves the shape and types.
- Calling `.validate()` in every handler by hand — one forgotten call is a bug; put it in the extractor.
- Forgetting `#[validate(nested)]` (validator) or `#[garde(dive)]` (garde) — inner structs are then **not** validated.
- Expecting `DefaultBodyLimit` to protect a streaming extractor such as `Multipart` — it limits buffered extractors only.
- Reading the body in middleware and passing the same request on — the stream is already consumed; rebuild it with `Body::from(bytes)`.
- Buffering a body in middleware without a size cap — that is an out-of-memory attack waiting to happen.
- Using `Cached<T>` with a type that is not `Clone`.
- Leaking raw `ValidationErrors` Debug output to clients — convert to your own stable JSON shape.

## Exercises

1. Add a `bio: Option<String>` field with `length(max = 200)` and test that `None` passes.
2. Add `ValidatedPath<T>` (a `FromRequestParts` wrapper around `Path<T>`) and use it on a new route.
3. Add a `tags: Vec<String>` field where every tag must be 2-10 characters (look at `#[validate(length(..))]` on items via a custom function).
4. Write a `unique_username` custom rule that rejects `"admin"` and `"root"`; unit-test the function alone.
5. Make `JsonOrForm<T>` also accept `application/x-yaml` by adding a third branch (parse with a crate of your choice).
6. Verify a webhook-style signature in the `/twice` flow: compare the middleware fingerprint with an `x-body-hash` header and reject mismatches with 400.

Previous: [Module 08](../module-08-errors)

Next: Module 10 - Tower Fundamentals (coming soon — published with its video)
