//! Module 09: Validation and custom extractors.
//! Topics: why `serde` alone is not validation, the `validator` crate
//! (`#[derive(Validate)]`), a reusable `ValidatedJson<T>` extractor (plus
//! Query and Form twins), the `garde` alternative, the axum-macros derives
//! (`FromRequest`, `FromRequestParts`, `FromRef`), `#[debug_handler]`,
//! `DefaultBodyLimit` (global and per route), an extractor that accepts
//! JSON *or* form bodies, `Cached<T>` (run an extractor once per request) and
//! reading a body twice (middleware that buffers it).
//! Run: cargo run -p module-09-validation   (port 3009)
//!
//! ## Lesson Reading Guide
//!
//! Module 05 showed the two extractor traits and built three by hand; Module
//! 08 gave every failure one shape. This module joins them: input is checked
//! BEFORE your handler runs, and failures come back as one JSON error.
//!
//! - Lesson 1: validation rules with `validator` (length, email, range,
//!   custom function, nested structs)
//! - Lesson 2: `ValidatedJson<T>`, `ValidatedQuery<T>`, `ValidatedForm<T>` —
//!   custom extractors that parse AND validate
//! - Lesson 3: the same rules with `garde`
//! - Lesson 4: derive macros — `#[derive(FromRequest)]`,
//!   `#[derive(FromRequestParts)]`, `#[derive(FromRef)]`
//! - Lesson 5: body size limits — `DefaultBodyLimit`
//! - Lesson 6: content negotiation on input — `JsonOrForm<T>`
//! - Lesson 7: `Cached<T>` and reading the body twice
//!
//! The rule of thumb for the whole module: **parse, don't validate** — after
//! an extractor succeeds, the value in your handler is already known good.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use axum::{
    body::{Body, Bytes},
    extract::{
        rejection::{FormRejection, JsonRejection, QueryRejection},
        DefaultBodyLimit, Extension, Form, FromRef, FromRequest, FromRequestParts, Query, Request, State,
    },
    http::{header, request::Parts, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use axum_extra::extract::Cached;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use validator::{Validate, ValidationError, ValidationErrors, ValidationErrorsKind};

// ============================================================================
// The one error type of this module
// ============================================================================

/// Everything an input step can fail with.
///
/// What it does: one variant per failure family; `#[from]` lets `?` convert
/// the extractor rejections automatically.
/// Why it matters: this is Module 08's idea applied to input. A client gets
/// the same `{ "error": .., "message"|"fields": .. }` JSON whether the body
/// was malformed JSON, the query was wrong or a field broke a rule.
#[derive(Debug, Error)]
enum ApiError {
    #[error("invalid json body: {0}")]
    Json(#[from] JsonRejection),
    #[error("invalid query string: {0}")]
    Query(#[from] QueryRejection),
    #[error("invalid form body: {0}")]
    Form(#[from] FormRejection),
    #[error("validation failed")]
    Validation(#[from] ValidationErrors),
    /// `garde` reports are not `std::error::Error`, so no `#[from]` here.
    #[error("validation failed")]
    Garde(garde::Report),
    #[error("send application/json or application/x-www-form-urlencoded")]
    UnsupportedMediaType,
    #[error("request body is too large")]
    TooLarge,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match &self {
            ApiError::Validation(errors) => {
                let mut fields = BTreeMap::new();
                flatten_validator_errors("", errors, &mut fields);
                validation_response(fields)
            }
            ApiError::Garde(report) => {
                let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (path, error) in report.iter() {
                    fields.entry(path.to_string()).or_default().push(error.to_string());
                }
                validation_response(fields)
            }
            ApiError::Json(rejection) => simple("invalid_json", rejection.status(), rejection.body_text()),
            ApiError::Query(rejection) => simple("invalid_query", rejection.status(), rejection.body_text()),
            ApiError::Form(rejection) => simple("invalid_form", rejection.status(), rejection.body_text()),
            ApiError::UnsupportedMediaType => simple("unsupported_media_type", StatusCode::UNSUPPORTED_MEDIA_TYPE, self.to_string()),
            ApiError::TooLarge => simple("payload_too_large", StatusCode::PAYLOAD_TOO_LARGE, self.to_string()),
        }
    }
}

fn simple(code: &'static str, status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "error": code, "message": message }))).into_response()
}

fn validation_response(fields: BTreeMap<String, Vec<String>>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({ "error": "validation_failed", "fields": fields })),
    )
        .into_response()
}

/// Flattens `validator`'s nested error tree into `"address.zip" -> [messages]`.
///
/// What it does: walks `Field`, `Struct` (nested) and `List` (vector items)
/// errors recursively and uses the rule's `message` when set, else its code.
/// Why it matters: front ends want a flat map keyed by field path to put each
/// message under the right input.
fn flatten_validator_errors(prefix: &str, errors: &ValidationErrors, out: &mut BTreeMap<String, Vec<String>>) {
    for (field, kind) in errors.errors() {
        let path = if prefix.is_empty() { field.to_string() } else { format!("{prefix}.{field}") };
        match kind {
            ValidationErrorsKind::Field(list) => {
                let messages = list
                    .iter()
                    .map(|error| error.message.as_ref().map(|m| m.to_string()).unwrap_or_else(|| error.code.to_string()))
                    .collect();
                out.insert(path, messages);
            }
            ValidationErrorsKind::Struct(inner) => flatten_validator_errors(&path, inner, out),
            ValidationErrorsKind::List(items) => {
                for (index, inner) in items {
                    flatten_validator_errors(&format!("{path}[{index}]"), inner, out);
                }
            }
        }
    }
}

// ============================================================================
// LESSON 1: Validation rules with `validator`
// ============================================================================

/// A nested struct: validated through `#[validate(nested)]` on the parent.
#[derive(Debug, Deserialize, Serialize, Validate)]
struct Address {
    #[validate(length(min = 2, max = 60, message = "city must be 2-60 characters"))]
    city: String,
    #[validate(length(equal = 6, message = "zip must be exactly 6 characters"))]
    zip: String,
}

/// The signup payload with every common rule in one place.
///
/// What it does: each attribute is one rule; `message` customises the text.
/// Why it matters: `serde` only proves the JSON had the right TYPES. It will
/// happily accept `age: 0` or `email: "lol"`. Rules belong on the struct, not
/// scattered across handlers.
#[derive(Debug, Deserialize, Serialize, Validate)]
struct Signup {
    #[validate(length(min = 3, max = 20, message = "username must be 3-20 characters"))]
    username: String,
    #[validate(email(message = "email is not valid"))]
    email: String,
    #[validate(range(min = 18, max = 120, message = "age must be between 18 and 120"))]
    age: u8,
    #[validate(custom(function = "strong_password"))]
    password: String,
    #[validate(nested)]
    address: Address,
}

/// A custom rule: any `fn(&T) -> Result<(), ValidationError>`.
///
/// What it does: needs 8+ characters and at least one digit.
/// Why it matters: when no built-in rule fits, a plain function is the
/// escape hatch — and it is unit-testable on its own.
fn strong_password(password: &str) -> Result<(), ValidationError> {
    if password.len() >= 8 && password.chars().any(|c| c.is_ascii_digit()) {
        Ok(())
    } else {
        let mut error = ValidationError::new("weak_password");
        error.message = Some(Cow::Borrowed("password needs 8+ characters and a digit"));
        Err(error)
    }
}

/// The query for `/search`.
#[derive(Debug, Deserialize, Validate)]
struct SearchQuery {
    #[validate(length(min = 1, max = 50, message = "q must be 1-50 characters"))]
    q: String,
    #[validate(range(min = 1, message = "page starts at 1"))]
    page: Option<u32>,
    #[validate(range(min = 1, max = 100, message = "per_page must be 1-100"))]
    per_page: Option<u32>,
}

/// The form for `/contact`.
#[derive(Debug, Deserialize, Validate)]
struct Contact {
    #[validate(length(min = 2, message = "name is too short"))]
    name: String,
    #[validate(email(message = "email is not valid"))]
    email: String,
    #[validate(length(min = 10, max = 500, message = "message must be 10-500 characters"))]
    message: String,
}

// ============================================================================
// LESSON 2: ValidatedJson / ValidatedQuery / ValidatedForm (custom extractors)
// ============================================================================

/// Parse the JSON body, then run `validate()`.
///
/// What it does: delegates parsing to axum's own `Json`, so size limits and
/// content-type checks keep working, then validates the value.
/// Why it matters: handlers that take `ValidatedJson<Signup>` cannot be
/// entered with invalid data — the signature is the contract.
struct ValidatedJson<T>(T);

impl<S, T> FromRequest<S> for ValidatedJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Validate,
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<T>::from_request(request, state).await?;
        value.validate()?;
        Ok(ValidatedJson(value))
    }
}

/// Parse the query string, then validate. Reads only `Parts`, so it can sit
/// anywhere in the argument list.
struct ValidatedQuery<T>(T);

impl<S, T> FromRequestParts<S> for ValidatedQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Validate,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(value) = Query::<T>::from_request_parts(parts, state).await?;
        value.validate()?;
        Ok(ValidatedQuery(value))
    }
}

/// Parse the urlencoded form body, then validate.
struct ValidatedForm<T>(T);

impl<S, T> FromRequest<S> for ValidatedForm<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Validate,
    Form<T>: FromRequest<S, Rejection = FormRejection>,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Form(value) = Form::<T>::from_request(request, state).await?;
        value.validate()?;
        Ok(ValidatedForm(value))
    }
}

/// POST /signup — `#[debug_handler]` gives readable compile errors.
///
/// What it does: with the `macros` feature, `#[axum::debug_handler]` replaces
/// the famous "the trait bound `fn(..): Handler<_, _>` is not satisfied" with
/// a message naming the exact argument that is wrong. Remove it in
/// production builds only if compile time matters.
#[axum::debug_handler]
async fn signup(ValidatedJson(input): ValidatedJson<Signup>) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "created": input.username, "email": input.email, "city": input.address.city })),
    )
}

/// GET /search?q=..&page=..&per_page=..
async fn search(ValidatedQuery(query): ValidatedQuery<SearchQuery>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "q": query.q,
        "page": query.page.unwrap_or(1),
        "per_page": query.per_page.unwrap_or(20),
    }))
}

/// POST /contact (form body)
async fn contact(ValidatedForm(form): ValidatedForm<Contact>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "thanks": form.name, "reply_to": form.email }))
}

// ============================================================================
// LESSON 3: The same idea with `garde`
// ============================================================================

/// `garde` flips the model: EVERY field needs a rule or `#[garde(skip)]`, so
/// forgetting to validate a field becomes a compile error.
#[derive(Debug, Deserialize, garde::Validate)]
struct GardeAddress {
    #[garde(length(min = 2, max = 60))]
    city: String,
    #[garde(length(min = 6, max = 6))]
    zip: String,
}

#[derive(Debug, Deserialize, garde::Validate)]
struct GardeSignup {
    #[garde(length(min = 3, max = 20))]
    username: String,
    #[garde(email)]
    email: String,
    #[garde(range(min = 18, max = 120))]
    age: u8,
    /// `dive` means "validate the inner struct too".
    #[garde(dive)]
    address: GardeAddress,
    /// Explicitly not validated.
    #[garde(skip)]
    newsletter: bool,
}

/// POST /garde/signup — validation called by hand inside the handler.
///
/// What it does: `Json` parses, `validate()` checks, `?` converts the report.
/// Why it matters: shows the no-extractor style. Prefer a `ValidatedJson`
/// extractor once two handlers need it — exactly what Lesson 2 builds.
async fn garde_signup(Json(input): Json<GardeSignup>) -> Result<Json<serde_json::Value>, ApiError> {
    garde::Validate::validate(&input).map_err(ApiError::Garde)?;
    Ok(Json(serde_json::json!({ "created": input.username, "newsletter": input.newsletter })))
}

// ============================================================================
// LESSON 4: Derive macros (FromRequest, FromRequestParts, FromRef)
// ============================================================================

/// `#[derive(FromRequest)]` with `via(Json)`: a tiny wrapper that delegates
/// to `Json<T>` and converts ITS rejection with `From<JsonRejection>`.
///
/// What it does: generates the whole impl you wrote by hand in Module 08's
/// `ApiJson`. Why it matters: three lines instead of twenty. `rejection(..)`
/// names the error type (it needs `From<JsonRejection>` — `ApiError` has it
/// through `#[from]`).
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
struct AppJson<T>(T);

#[derive(Debug, Deserialize)]
struct NewNote {
    title: String,
}

/// POST /derive/json — body errors come back as `ApiError` JSON.
async fn derive_json(AppJson(note): AppJson<NewNote>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "saved": note.title }))
}

#[derive(Debug, Deserialize)]
struct PageParams {
    page: Option<u32>,
    per_page: Option<u32>,
}

/// `#[derive(FromRequestParts)]` for a struct of several extractors.
///
/// What it does: every field is extracted in order; `via(Path)` means "use
/// `Path<FieldType>` and unwrap it". Fields without `via` must implement
/// `FromRequestParts` themselves (like `HeaderMap`).
/// Why it matters: handlers with five extractors become one argument, and the
/// bundle is reusable across routes.
#[derive(FromRequestParts)]
struct ListRequest {
    #[from_request(via(axum::extract::Path))]
    id: u32,
    #[from_request(via(Query))]
    paging: PageParams,
    headers: HeaderMap,
}

/// GET /derive/lists/{id}?page=..&per_page=..
async fn derive_list(request: ListRequest) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "list": request.id,
        "page": request.paging.page.unwrap_or(1),
        "per_page": request.paging.per_page.unwrap_or(20),
        "user_agent": request.headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()),
    }))
}

/// App configuration, shared read-only.
#[derive(Debug, Serialize)]
struct Config {
    app_name: &'static str,
    max_upload_bytes: usize,
}

/// `#[derive(FromRef)]` on the app state.
///
/// What it does: generates `impl FromRef<AppState> for Arc<Config>` (and one
/// per other field) — Module 07 wrote these by hand. `#[from_ref(skip)]`
/// excludes a field.
/// Why it matters: the macro scales the sub-state pattern to large states.
#[derive(Clone, FromRef)]
struct AppState {
    config: Arc<Config>,
    #[from_ref(skip)]
    started: Arc<AtomicU64>,
}

/// GET /derive/state — asks for the `Config` slice AND the whole state.
///
/// What it does: `State<Arc<Config>>` works because of the derived `FromRef`;
/// `State<AppState>` still works too (the skipped field is simply not
/// available as its own sub-state). Each call bumps the shared counter.
async fn derive_state(State(config): State<Arc<Config>>, State(whole): State<AppState>) -> Json<serde_json::Value> {
    let calls = whole.started.fetch_add(1, Ordering::Relaxed) + 1;
    Json(serde_json::json!({ "config": &*config, "calls_so_far": calls }))
}

// ============================================================================
// LESSON 5: Body size limits
// ============================================================================

/// POST /limits/{tiny,normal,big} — echoes how many bytes arrived.
///
/// What it does: reading `Bytes` buffers the body, and `DefaultBodyLimit`
/// decides how much is allowed. Axum's built-in default is 2 MB; this module
/// sets a global 1 KiB so the effect is easy to see, then overrides per route.
/// Why it matters: an unlimited body is a denial-of-service hole. Limits only
/// apply to extractors that BUFFER the body (`Bytes`, `String`, `Json`,
/// `Form`); streaming extractors are unaffected (Modules 26-29).
async fn body_size(body: Result<Bytes, axum::extract::rejection::BytesRejection>) -> Result<Json<serde_json::Value>, ApiError> {
    match body {
        Ok(bytes) => Ok(Json(serde_json::json!({ "received_bytes": bytes.len() }))),
        Err(_) => Err(ApiError::TooLarge),
    }
}

// ============================================================================
// LESSON 6: JsonOrForm<T> — accept either body type
// ============================================================================

/// Accepts `application/json` OR `application/x-www-form-urlencoded`.
///
/// What it does: looks at `Content-Type`, then delegates to `Json<T>` or
/// `Form<T>`. Why it matters: one endpoint serves both a JavaScript client
/// and a plain HTML `<form>`. Any "several formats, one handler" API uses
/// this shape.
struct JsonOrForm<T>(T);

impl<S, T> FromRequest<S> for JsonOrForm<T>
where
    S: Send + Sync,
    Json<T>: FromRequest<()>,
    Form<T>: FromRequest<()>,
    T: 'static,
{
    type Rejection = Response;

    async fn from_request(request: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");

        if content_type.starts_with("application/json") {
            let Json(value) = Json::<T>::from_request(request, &()).await.map_err(IntoResponse::into_response)?;
            Ok(JsonOrForm(value))
        } else if content_type.starts_with("application/x-www-form-urlencoded") {
            let Form(value) = Form::<T>::from_request(request, &()).await.map_err(IntoResponse::into_response)?;
            Ok(JsonOrForm(value))
        } else {
            Err(ApiError::UnsupportedMediaType.into_response())
        }
    }
}

#[derive(Debug, Deserialize)]
struct Greeting {
    name: String,
}

/// POST /either — try `-H 'content-type: application/json' -d '{"name":"A"}'`
/// and `-d 'name=A'`.
async fn either(JsonOrForm(greeting): JsonOrForm<Greeting>) -> String {
    format!("hello {} (accepted json or form)\n", greeting.name)
}

// ============================================================================
// LESSON 7: Cached<T> and reading the body twice
// ============================================================================

/// How many times the "expensive" extraction really ran (process-wide).
static LOOKUPS: AtomicU64 = AtomicU64::new(0);

/// A pretend-expensive per-request value (think: database lookup of the
/// current user).
///
/// What it does: every REAL extraction bumps a global counter and returns it.
/// Why it matters: if two extractors (or an extractor and a handler) both ask
/// for the same lookup, it runs twice. `Cached<T>` stores the first result in
/// the request extensions and reuses it. `T` must be `Clone`.
#[derive(Clone)]
struct ExpensiveLookup(u64);

impl<S: Send + Sync> FromRequestParts<S> for ExpensiveLookup {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(_parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(ExpensiveLookup(LOOKUPS.fetch_add(1, Ordering::SeqCst) + 1))
    }
}

/// GET /cached — asks twice via `Cached`, runs ONCE.
async fn cached(Cached(first): Cached<ExpensiveLookup>, Cached(second): Cached<ExpensiveLookup>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "first": first.0, "second": second.0, "same_value": first.0 == second.0 }))
}

/// GET /uncached — asks twice WITHOUT `Cached`, runs TWICE.
async fn uncached(first: ExpensiveLookup, second: ExpensiveLookup) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "first": first.0, "second": second.0, "same_value": first.0 == second.0 }))
}

/// A body fingerprint computed by middleware.
#[derive(Clone)]
struct BodyChecksum(u64);

/// Buffers the body, fingerprints it, then PUTS IT BACK.
///
/// What it does: `to_bytes` consumes the body stream; `Body::from(bytes)`
/// makes a fresh body for the next layer, so the handler can read it again.
/// Why it matters: a request body is a stream — read once, gone. Signature
/// verification (webhooks), audit logs and caching all need the bytes before
/// the handler parses them. Always cap the size you buffer.
async fn buffer_and_fingerprint(request: Request, next: Next) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.map_err(|_| ApiError::TooLarge)?;
    let checksum = fnv1a(&bytes);
    let mut request = Request::from_parts(parts, Body::from(bytes));
    request.extensions_mut().insert(BodyChecksum(checksum));
    Ok(next.run(request).await)
}

/// FNV-1a 64-bit: a tiny non-cryptographic hash (use HMAC-SHA256 for real
/// signatures).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

/// POST /twice — middleware read the body, the handler reads it AGAIN.
async fn twice(Extension(checksum): Extension<BodyChecksum>, body: String) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "checksum_from_middleware": format!("{:016x}", checksum.0),
        "body_seen_by_handler": body,
        "checksum_matches": fnv1a(body.as_bytes()) == checksum.0,
    }))
}

// ============================================================================
// Wiring
// ============================================================================

async fn dashboard() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "module": "09 Validation and custom extractors",
        "lessons": [
            "POST /signup {json}            ValidatedJson<Signup> (validator, nested, custom rule)",
            "GET  /search?q=..              ValidatedQuery<SearchQuery>",
            "POST /contact {form}           ValidatedForm<Contact>",
            "POST /garde/signup {json}      garde instead of validator",
            "POST /derive/json {json}       #[derive(FromRequest)] AppJson<T>",
            "GET  /derive/lists/{id}?page=  #[derive(FromRequestParts)] bundle",
            "GET  /derive/state             #[derive(FromRef)] sub-state",
            "POST /limits/tiny|normal|big   DefaultBodyLimit (8 B / 1 KiB / 1 MiB)",
            "POST /either                   JsonOrForm<T>",
            "GET  /cached  GET /uncached    Cached<T> vs plain extractor",
            "POST /twice                    body buffered in middleware, read again"
        ]
    }))
}

/// Builds the whole router (also used by the tests).
fn build_app() -> Router {
    let state = AppState {
        config: Arc::new(Config { app_name: "axum-course", max_upload_bytes: 1024 * 1024 }),
        started: Arc::new(AtomicU64::new(0)),
    };

    Router::new()
        .route("/", get(dashboard))
        .route("/signup", post(signup))
        .route("/search", get(search))
        .route("/contact", post(contact))
        .route("/garde/signup", post(garde_signup))
        .route("/derive/json", post(derive_json))
        .route("/derive/lists/{id}", get(derive_list))
        .route("/derive/state", get(derive_state))
        // Per-route limits override the global one below.
        .route("/limits/tiny", post(body_size).layer(DefaultBodyLimit::max(8)))
        .route("/limits/normal", post(body_size))
        .route("/limits/big", post(body_size).layer(DefaultBodyLimit::max(1024 * 1024)))
        .route("/either", post(either))
        .route("/cached", get(cached))
        .route("/uncached", get(uncached))
        .route("/twice", post(twice).layer(middleware::from_fn(buffer_and_fingerprint)))
        // Global default for every route that does not override it.
        .layer(DefaultBodyLimit::max(1024))
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let port = std::env::var("AXUM_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3009);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("could not bind port {port}: {error}"));

    println!("Module 09 (Validation and custom extractors) listening on http://127.0.0.1:{port}");
    println!("Try it:  curl -s http://127.0.0.1:{port}/");

    axum::serve(listener, build_app()).await.expect("server stopped unexpectedly");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    async fn send(request: axum::http::Request<Body>) -> (StatusCode, String) {
        let response = build_app().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn json_post(path: &str, body: &str) -> axum::http::Request<Body> {
        axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    const GOOD: &str = r#"{"username":"asha","email":"asha@example.com","age":30,"password":"hunter2hunter","address":{"city":"Surat","zip":"395007"}}"#;

    #[tokio::test]
    async fn valid_signup_is_created() {
        let (status, body) = send(json_post("/signup", GOOD)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn invalid_signup_lists_every_broken_field_including_nested() {
        let bad = r#"{"username":"a","email":"nope","age":5,"password":"short","address":{"city":"S","zip":"1"}}"#;
        let (status, body) = send(json_post("/signup", bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        for field in ["username", "email", "age", "password", "address.city", "address.zip"] {
            assert!(body.contains(field), "missing {field} in {body}");
        }
    }

    #[tokio::test]
    async fn garde_validates_nested() {
        let bad = r#"{"username":"asha","email":"asha@example.com","age":30,"address":{"city":"S","zip":"395007"},"newsletter":true}"#;
        let (status, body) = send(json_post("/garde/signup", bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("address.city"), "{body}");
    }

    #[tokio::test]
    async fn derive_json_uses_api_error() {
        let (status, body) = send(json_post("/derive/json", "{bad")).await;
        assert!(status.is_client_error());
        assert!(body.contains("invalid_json"), "{body}");
    }

    #[tokio::test]
    async fn body_limits_global_and_per_route() {
        let big = "x".repeat(2000);
        let (status, _) = send(axum::http::Request::post("/limits/normal").body(Body::from(big.clone())).unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = send(axum::http::Request::post("/limits/big").body(Body::from(big)).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(axum::http::Request::post("/limits/tiny").body(Body::from("123456789")).unwrap()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn json_or_form_accepts_both_and_rejects_others() {
        let (status, _) = send(json_post("/either", r#"{"name":"A"}"#)).await;
        assert_eq!(status, StatusCode::OK);
        let form = axum::http::Request::post("/either")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("name=A"))
            .unwrap();
        assert_eq!(send(form).await.0, StatusCode::OK);
        let plain = axum::http::Request::post("/either").header("content-type", "text/plain").body(Body::from("x")).unwrap();
        assert_eq!(send(plain).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn cached_runs_once_uncached_runs_twice() {
        let (_, cached_body) = send(axum::http::Request::get("/cached").body(Body::empty()).unwrap()).await;
        assert!(cached_body.contains(r#""same_value":true"#), "{cached_body}");
        let (_, uncached_body) = send(axum::http::Request::get("/uncached").body(Body::empty()).unwrap()).await;
        assert!(uncached_body.contains(r#""same_value":false"#), "{uncached_body}");
    }

    #[tokio::test]
    async fn body_can_be_read_twice() {
        let (status, body) = send(axum::http::Request::post("/twice").body(Body::from("hello")).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#""checksum_matches":true"#), "{body}");
    }
}
