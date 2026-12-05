//! Module 08: Error handling.
//! Topics: one `AppError` enum implementing `IntoResponse`, `thiserror` for
//! the enum, `anyhow` for give-up paths, `?` in handlers, customizing
//! extractor rejections (`WithRejection` from axum-extra), the global 404
//! through the app error, catching fallible services with
//! `HandleErrorLayer` + `TimeoutLayer`, and problem-details-style JSON.
//! Run: cargo run -p module-08-errors   (port 3008)
//!
//! ## Lesson Reading Guide
//!
//! Modules 02–06 sprinkled ad-hoc statuses; this module replaces all of that
//! with ONE error type that every handler returns (`Result<_, AppError>`)
//! and the framework turns into responses. The lesson's shape:
//!
//! - Lesson 1: the `AppError` enum (thiserror) + `IntoResponse`
//! - Lesson 2: `?` everywhere — a notes CRUD that only knows `Result`
//! - Lesson 3: the `anyhow` escape hatch (context + 500)
//! - Lesson 4: extractor rejections become values (`WithRejection`)
//! - Lesson 5: the global 404 — fallback through the same error type
//! - Lesson 6: services that fail (`TimeoutLayer` caught by `HandleErrorLayer`)
//! - Lesson 7: more conversions — `From<ParseIntError>`, `From<io::Error>`,
//!   `Path`/`Query` rejections, `ErrorResponse` for quick `?` chains
//! - Lesson 8: panics (`CatchPanicLayer`) and an error-logging middleware that
//!   reads a marker the error stored in the response extensions
//! - Lesson 9: BUILD YOUR OWN — a second error flavor (`ApiError` builder), a
//!   custom rejection type, and your own `ApiResult` conventions
//!
//! The JSON every failure returns follows RFC 9457's `application/problem+json`
//! spirit: { type, title, status, detail } — machine-readable, human-readable.

use std::time::Duration;

use anyhow::Context; // brings the `.context(...)` method into scope
use axum::{
    error_handling::HandleErrorLayer,
    extract::{
        rejection::{JsonRejection, PathRejection, QueryRejection},
        Path, Query, Request,
    },
    http::{header, StatusCode, Uri},
    middleware::{self, Next},
    response::{ErrorResponse, IntoResponse, Json, Response},
    routing::{get, post},
    BoxError, Router,
};
use axum::extract::FromRequest;
use axum_extra::extract::WithRejection;
use std::any::Any;
use tower_http::catch_panic::CatchPanicLayer;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// ============================================================================
// LESSON 1: One AppError to rule the module (thiserror + IntoResponse)
// ============================================================================

/// Everything the module can fail with — one enum, client-measurable.
///
/// What it does: `#[derive(Error, Debug)]` gives Display + `From` chains;
/// the `#[error("...")]` strings are pure messages for logs.
/// Why it matters: this enum is the course's error spine: Module 14 (sqlx
/// errors), Module 15 (layered apps) and all capstones return IT. Status
/// codes are data: `is_a_client_error()` splits 4xx/5xx responsibility lines
/// so response building stays data-driven instead of scattered.
#[derive(Error, Debug)]
enum AppError {
    /// The row was not there; `0` is the id in the message.
    #[error("resource {0} not found")]
    NotFound(u64),
    /// The client's input was wrong; carries the why.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// A service broke underneath the request; carries an internal why.
    #[error("service unavailable: {0}")]
    StorageDown(String),
    /// The extraction of any body went wrong (Module 05 rejection family).
    #[error("request body rejected: {0}")]
    BodyRejected(String),
    /// The deadline fired before an answer existed (tower Timeout lesson).
    #[error("request timed out")]
    TimedOut,
    /// Everything unclassified — never leak internals with detail!
    #[error("internal error")]
    Internal,
    /// No route matched this path (the global fallback).
    #[error("route {0} not found")]
    RouteNotFound(String),
    /// The path exists but not for this method.
    #[error("method not allowed")]
    MethodNotAllowed,
}

impl AppError {
    /// The HTTP status each variant deserves, and its problem "type" slug.
    ///
    /// Why a method and not a match in the IntoResponse impl: handlers and
    /// tests reuse it (the quiz: "what if we version these codes?" — change
    /// once, everywhere follows).
    fn status_and_type(&self) -> (StatusCode, &'static str) {
        match self {
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "resource-not-found"),
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, "invalid-request"),
            AppError::StorageDown(_) => (StatusCode::SERVICE_UNAVAILABLE, "storage-unavailable"),
            AppError::BodyRejected(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid-body"),
            AppError::TimedOut => (StatusCode::GATEWAY_TIMEOUT, "request-timeout"),
            AppError::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
            AppError::RouteNotFound(_) => (StatusCode::NOT_FOUND, "route-not-found"),
            AppError::MethodNotAllowed => (StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed"),
        }
    }
}

/// The problem-details body — one shape for every failure in the module.
///
/// What it does: `{"type": ..., "title": ..., "status": ..., "detail": ...}`;
/// `title` from the variant Display, `detail` the extra string when any.
/// Why it matters: clients program against THIS. Never again "`err` JSON vs
/// `error` vs `message`": the module always answers the same envelope with
/// the same Content-Type.
#[derive(Serialize)]
struct Problem {
    #[serde(rename = "type")]
    problem_type: String,
    title: String,
    status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// The ONE bridge: every `AppError` becomes its final response here.
///
/// What it does: builds the problem body from the variant, sets the paired
/// status and the `application/problem+json` content type.
/// Why it matters: handlers never see status codes; they `Err(..)` and this
/// impl decides. `Internal` additionally hides the real string from clients
/// (privacy) — production code logs the real reason via tracing (Module 37).
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, problem_type) = self.status_and_type();
        let detail = match &self {
            AppError::NotFound(id) => Some(format!("looked up row {id}")),
            AppError::BadRequest(msg) => Some(msg.clone()),
            AppError::StorageDown(msg) => Some(msg.clone()),
            AppError::BodyRejected(msg) => Some(msg.clone()),
            AppError::TimedOut => Some("the server gave up before an answer existed".to_string()),
            AppError::Internal => Some("the fault is ours; try again later".to_string()),
            AppError::RouteNotFound(path) => Some(format!("nothing is mounted at {path}")),
            AppError::MethodNotAllowed => Some("this path exists, but not for this HTTP method".to_string()),
        };
        let problem = Problem {
            problem_type: format!("https://axum-course.dev/problems/{problem_type}"),
            title: self.to_string(),
            status: status.as_u16(),
            detail,
        };
        let marker = ErrorInfo { status: status.as_u16(), message: self.to_string() };
        let mut response = (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            serde_json::to_string(&problem).unwrap_or_else(|_| {
                r#"{"title":"serialization of the problem failed"}"#.to_string()
            }),
        )
            .into_response();
        // Lesson 8: leave a marker for the logging middleware.
        response.extensions_mut().insert(marker);
        response
    }
}

/// The success twin every handler in this module shares.
type ApiResult<T> = Result<T, AppError>;

// ============================================================================
// LESSON 2: `?` everywhere — a tiny CRUD where every handler is Result-shaped
// ============================================================================

/// In-memory fake database: the ids this module pretends to have.
fn fake_db_has(id: u64) -> bool {
    id == 1 || id == 2
}

/// The entry point: fallback (Lesson 5) and the handled timeout (Lesson 6).
///
/// What it does: registers the routes, sets the global fallback through the
/// SAME AppError, adds the handled-timeout stack on one route only, and
/// binds port 3008. No `.with_state` here — no shared state is needed.
/// Why it matters: from this module on, domain failures are VALUES: handlers
/// return `ApiResult` and the ONE IntoResponse impl builds every failure.
/// `Ok` / `Err` becomes the entire HTTP story for domain work.
#[tokio::main]
async fn main() {
    let app = Router::new()
        .route("/", get(dashboard))
        .route("/notes/{id}", get(read_note))
        .route("/divide", post(divide))
        .route("/give-up", post(give_up))
        .route("/strict-echo", post(strict_echo))
        // ---- Lesson 7: more conversions ---------------------------------
        .route("/parse/{text}", get(parse_number))
        .route("/read-file/{name}", get(read_file))
        .route("/typed-id/{id}", get(typed_id))
        .route("/limit", get(limited))
        .route("/quick-error", get(quick_error))
        .route("/error-response", get(error_response_demo))
        // ---- Lesson 8: panics and error logging -------------------------
        .route("/panic", get(always_panics))
        // ---- Lesson 9: your own error flavor ----------------------------
        .route("/custom/orders/{id}", get(custom_order))
        .route("/custom/body", post(custom_body))
        // Lesson 6: fallible-service demo: /slow gets a 1-second
        // TimeoutLayer, and HandleErrorLayer OUTSIDE it turns the timeout
        // BoxError into problem JSON. Layer order matters (verified from
        // axum's middleware docs: each new layer wraps all previous layers,
        // so the LAST-added layer is the OUTERMOST): HandleErrorLayer is
        // added last, so it sits around TimeoutLayer and CATCHES its
        // Elapsed error. Reversed, the timeout would escape past the
        // error layer and never reach our converter.
        .route(
            "/slow",
            get(slow_handler)
                .layer(tower::timeout::TimeoutLayer::new(Duration::from_secs(1)))
                .layer(HandleErrorLayer::new(timeout_problem)),
        )
        // Lesson 5: ANY unmatched path answers as a problem JSON, from the
        // same error conversion by returning AppError from the fallback.
        .fallback(global_not_found)
        // Lesson 5b: a 405 in the same problem shape.
        .method_not_allowed_fallback(method_not_allowed)
        // Lesson 8: layers run outside-in; the LAST one added is outermost.
        // The logger must see responses produced by the panic catcher, so the
        // catcher is added FIRST (inner) and the logger after it (outer).
        .layer(CatchPanicLayer::custom(panic_to_problem))
        .layer(middleware::from_fn(log_errors));

    let port = std::env::var("AXUM_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3008);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("could not bind port {port}: {error}"));

    println!("Module 08 (Error handling) listening on http://127.0.0.1:{port}");
    println!("Try it:  curl -si http://127.0.0.1:{port}/notes/1");
    println!("         then /notes/0 (404 problem), /divide b=0, /give-up, /slow (timeout)");

    axum::serve(listener, app).await.expect("server stopped unexpectedly");
}

async fn dashboard() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "module": "08 Error handling",
        "lessons": [
            "GET  /notes/{id}     Result<_, AppError> — 404 problem for missing",
            "POST /divide {json}  domain rule as Err(BadRequest) — problem 400",
            "POST /give-up {json} the anyhow escape hatch (500)",
            "POST /strict-echo {json} WithRejection: 422 problem on bad body",
            "GET  /slow           TimeoutLayer -> 504 problem (handled service error)",
            "ANY  /whatever       the global 404 problem JSON",
            "GET  /parse/{text}   From<ParseIntError> -> 400 problem",
            "GET  /read-file/{n}  From<io::Error> -> 404 or 500 problem",
            "GET  /typed-id/{id}  WithRejection<Path<u32>> -> 400 problem",
            "GET  /limit?n=..     WithRejection<Query<..>> -> 400 problem",
            "GET  /quick-error    Result<_, (StatusCode, &str)> quick style",
            "GET  /error-response ErrorResponse + ? on mixed error types",
            "GET  /panic          CatchPanicLayer -> 500 problem",
            "GET  /custom/orders/{id}  ApiError builder (second flavor)",
            "POST /custom/body {json}  ApiJson<T> custom extractor + rejection"
        ]
    }))
}

/// Stand-in for a fallible repository call (Module 14 replaces it with sqlx).
///
/// What it does: pretends to consult a storage and reports misses as typed
/// `Err(AppError::NotFound(id))` values.
/// Why it matters: data-access functions that return Results are the `?`
/// fuel for every handler ahead — this is database-shaped code already.
fn load_note(id: u64) -> Result<serde_json::Value, AppError> {
    if fake_db_has(id) {
        Ok(serde_json::json!({ "id": id, "title": "a stored note" }))
    } else {
        Err(AppError::NotFound(id))
    }
}

/// GET /notes/{id} — the `?` flow: Err values ride to the response bridge.
///
/// What it does: one line of business — `load_note(id)?` — then a plain
/// Ok. The failure path never mentions HTTP.
/// Why it matters: `?` propagates AppError up and the framework converts
/// the returned Result: Ok branch -> 200 + JSON, Err branch -> the problem
/// response. Compare Module 04's hand-built fake-404s: misses are now
/// typed values, not status-picking cases.
async fn read_note(Path(id): Path<u64>) -> ApiResult<Json<serde_json::Value>> {
    let note = load_note(id)?;
    Ok(Json(note))
}

/// The request for the divide lesson: a and b as ints.
#[derive(Deserialize)]
struct Division {
    a: i64,
    b: i64,
}

/// POST /divide {"a":10,"b":2} — the Ok path does math, the Err path a rule.
///
/// What it does: zero divisor -> `Err(BadRequest(..))`, problem JSON 400;
/// anything else -> the plain math answer. Note the extractor is PLAIN
/// `Json<Division>`: a malformed body gets axum's DEFAULT text rejection —
/// compare with /strict-echo for the customized version.
/// Why it matters: domain rules live in the handler and wire shape in the
/// problem body; the failure branch reads like an `if`, not an HTTP call.
async fn divide(division_input: Json<Division>) -> ApiResult<Json<serde_json::Value>> {
    if division_input.b == 0 {
        return Err(AppError::BadRequest("cannot divide by zero".to_string()));
    }
    let ratio = division_input.a as f64 / division_input.b as f64;
    Ok(Json(serde_json::json!({
        "a": division_input.a,
        "b": division_input.b,
        "ratio": ratio
    })))
}

// ============================================================================
// LESSON 3: The anyhow escape hatch (fall hard, 500 everywhere)
// ============================================================================

/// The HTTP-side wrapper for anyhow::Error — the SIX-line 500 factory.
///
/// What it does: holds the anyhow error and, as IntoResponse, always
/// answers the Internal problem (the details go to the log, not the wire).
/// Why it matters: anyhow::Error does not know HTTP, so THIS wrapper is the
/// bridge; the From impl below is the hook `?` uses to convert. The full
/// handler using this wrapper is `give_up` underneath the impls.
struct AnyhowError(anyhow::Error);

// The one conversion `?` and `bail!` need: anyhow::Error => AnyhowError.
impl From<anyhow::Error> for AnyhowError {
    fn from(error: anyhow::Error) -> Self {
        AnyhowError(error)
    }
}

impl IntoResponse for AnyhowError {
    fn into_response(self) -> Response {
        // Production would log here with tracing (Module 37); eprintln does
        // the course's job — `{:#}` prints the message AND all its causes.
        eprintln!("internal (anyhow): {:#}", self.0);
        AppError::Internal.into_response()
    }
}

/// The anyhow core: plain `anyhow::Result` — the exact shape from anyhow's
/// own docs, where `bail!`, `.context()` and `?` all work naturally.
///
/// What it does: `bail!` fails right now with a message; `.context()`
/// annotates the NEXT failure; `?` bubbles everything up as `anyhow::Error`.
fn dangerous_math(input: &Division) -> anyhow::Result<serde_json::Value> {
    // bail!: return Err right now with this message — the short form of
    // `return Err(anyhow!(..))`.
    if input.b < 0 {
        anyhow::bail!("negative operands are not accepted (b = {})", input.b);
    }
    // `.context()` annotates the NEXT failure (like a stack-trace line);
    // the `?` here stays INSIDE anyhow's error type.
    let sum = input
        .a
        .checked_add(input.b)
        .context("integer overflow while computing the sum")?;
    Ok(serde_json::json!({ "sum": sum }))
}

/// POST /give-up {"a":1,"b":2} — anyhow for handlers that "just fail" hard.
///
/// What it does: calls the `dangerous_math` world and converts its
/// `anyhow::Error`s with `?` (via the From impl above). Because
/// anyhow::Error does not know HTTP, the small `AnyhowError` wrapper is
/// what makes it IntoResponse.
/// Why it matters: when the operation's failure modes are "unknown, and the
/// answer is always 500", anyhow buys compact `?`/`bail!` chains without an
/// enum wilderness — the wrapper is a stock 500 factory for the function.
/// Try `{"a":1,"b":2}` (200), `{"a":1,"b":-2}` (the bail! path) and
/// `{"a":9223372036854775807,"b":1}` (the `.context()` overflow path).
async fn give_up(Json(input): Json<Division>) -> Result<Json<serde_json::Value>, AnyhowError> {
    // `?` crosses the border: anyhow::Error -> AnyhowError -> response.
    let value = dangerous_math(&input)?;
    Ok(Json(value))
}

// ============================================================================
// LESSON 4: WithRejection — extractor rejections become AppError values
// ============================================================================

/// The From<JsonRejection> bridge: extractor failures enter the same enum.
///
/// What it does: maps each rejection flavor onto a BodyRejected problem
/// (content-type issues stay "the client sent this").
/// Why it means everything: Module 05's handlers saw raw 415/422 texts; THIS
/// module renders them as problem JSON with a uniform shape, and handlers
/// return the one ApiResult everywhere.
impl From<JsonRejection> for AppError {
    fn from(rejection: JsonRejection) -> Self {
        AppError::BodyRejected(rejection.body_text())
    }
}

/// POST /strict-echo {"echo":"hi"} — Module 05's extractor with THIS
/// module's error envelope.
///
/// What it does: `WithRejection<Json<T>, _>` keeps the Json extractor's
/// parsing but its rejection is `AppError::from(rejection)` — problem JSON
/// 422 with the same problem shape as everything else in the module.
/// Try: valid echo, missing field, wrong type.
/// Why it matters: the "customized rejection" pattern for real APIs: type
/// mismatch = 422 invalid-body; published API shows consumers ONE envelope.
/// The payload type stays plain `Json<T>` under the hood thanks to the
/// wrapper's Deref-ish passthrough.
async fn strict_echo(
    WithRejection(input, _): WithRejection<Json<StrictEcho>, AppError>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({ "echoed": input.echo })))
}

#[derive(Deserialize)]
struct StrictEcho {
    echo: String,
}

// ============================================================================
// LESSON 5: The global 404 — fallback through the same error
// ============================================================================

/// The fallback: any unmatched path -> a problem JSON, built by AppError.
///
/// What it does: returns `Err(RouteNotFound(path))` and lets the Lesson-1 bridge
/// draw the response; the 404 detail names the path that matched nothing.
/// Why it matters: Module 04 made out-of-place 404s bespoke; now the same
/// error type builds them. One `impl IntoResponse`, EVERY edge coherent.
async fn global_not_found(uri: Uri) -> ApiResult<Json<serde_json::Value>> {
    Err(AppError::RouteNotFound(uri.path().to_string()))
}

/// The 405 twin: the path exists, the method does not.
async fn method_not_allowed() -> ApiResult<Json<serde_json::Value>> {
    Err(AppError::MethodNotAllowed)
}

// ============================================================================
// LESSON 6: Services that fail — TimeoutLayer caught by HandleErrorLayer
// ============================================================================

/// GET /slow — takes 3 seconds; the layer above allows 1; so: a 504 problem.
///
/// What it does: sleeps 3 seconds (Tokio timer); the module's only
/// service-failure demo. The sleep stands in for a real long computation
/// whose deadline expired anyway.
/// Why it matters: handler Results cannot catch a TIMEOUT — the failure
/// happens in tower layers; `HandleErrorLayer` is the one bridge from the
/// tower `BoxError` world back to our HTTP problem realm: check the error
/// type, answer the matching problem. Pattern that survives the layer
/// studies of Modules 10/12.
async fn slow_handler() -> String {
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The response below never actually leaves: the outer layers have
    // already converted the timeout into a problem response.
    "three full seconds — you never saw this\n".to_string()
}

/// The BoxError -> problem converter for the timeout stack.
///
/// What it does: tower layers talk `BoxError`; this handler downcasts and
/// translates: `Elapsed` (the 1s timeout fired) -> 504 problem; anything
/// else -> the storage-unavailable 503 problem. Inside THIS demo only
/// Elapsed can actually happen; the other arm is the pattern for real
/// towers.
/// Why it matters: HandleErrorLayer accepts any `IntoResponse` (or a
/// `Result` of one); returning `ApiResult` means the SAME Lesson-1 bridge
/// builds the wire response for a failure tower produced — one envelope
/// for handler errors AND service errors.
async fn timeout_problem(error: BoxError) -> ApiResult<Json<serde_json::Value>> {
    match error.downcast_ref::<tower::timeout::error::Elapsed>() {
        Some(_) => Err(AppError::TimedOut),
        None => Err(AppError::StorageDown(
            "a tower service failed underneath the request".to_string(),
        )),
    }
}

// ============================================================================
// LESSON 7: More conversions — let `?` do the work
// ============================================================================

/// `ParseIntError` -> `AppError`: the client sent text where a number belongs.
///
/// Why it matters: every `impl From<X> for AppError` is one more error type
/// `?` can swallow. Handlers keep one signature, `ApiResult<T>`.
impl From<std::num::ParseIntError> for AppError {
    fn from(error: std::num::ParseIntError) -> Self {
        AppError::BadRequest(format!("not a number: {error}"))
    }
}

/// `io::Error` -> `AppError`: map by KIND, never leak the OS message.
impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            // Teaching shortcut: reuses NotFound, so the detail reads "looked up row 0".
            // A real app would add a dedicated variant such as FileNotFound.
            std::io::ErrorKind::NotFound => AppError::NotFound(0),
            _ => {
                eprintln!("io error: {error}");
                AppError::Internal
            }
        }
    }
}

impl From<PathRejection> for AppError {
    fn from(rejection: PathRejection) -> Self {
        AppError::BadRequest(rejection.body_text())
    }
}

impl From<QueryRejection> for AppError {
    fn from(rejection: QueryRejection) -> Self {
        AppError::BadRequest(rejection.body_text())
    }
}

/// GET /parse/{text} — `?` converts `ParseIntError` automatically.
async fn parse_number(Path(text): Path<String>) -> ApiResult<Json<i64>> {
    let number: i64 = text.parse()?;
    Ok(Json(number * 2))
}

/// GET /read-file/{name} — `?` converts `io::Error` automatically.
///
/// Only the name `notes.txt` is allowed to be read (and it does not exist, so
/// you see the 404 mapping); anything else is refused first. NEVER join a
/// user-supplied name into a path unchecked — Module 27 covers traversal.
async fn read_file(Path(name): Path<String>) -> ApiResult<String> {
    if name != "notes.txt" && name != "secret.txt" {
        return Err(AppError::BadRequest("only notes.txt or secret.txt are readable here".to_string()));
    }
    let text = std::fs::read_to_string(format!("/definitely/not/here/{name}"))?;
    Ok(text)
}

/// GET /typed-id/{id} — extractor rejection for `Path` in problem JSON.
async fn typed_id(
    WithRejection(Path(id), _): WithRejection<Path<u32>, AppError>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({ "id": id })))
}

#[derive(Deserialize)]
struct Limit {
    n: u32,
}

/// GET /limit?n=5 — extractor rejection for `Query` in problem JSON.
async fn limited(
    WithRejection(Query(limit), _): WithRejection<Query<Limit>, AppError>,
) -> ApiResult<Json<serde_json::Value>> {
    if limit.n > 100 {
        return Err(AppError::BadRequest("n must be at most 100".to_string()));
    }
    Ok(Json(serde_json::json!({ "n": limit.n })))
}

/// GET /quick-error — the minimal style: `(StatusCode, &str)` as the error.
///
/// What it does: no enum at all. Why it matters: fine for prototypes and
/// tiny services; it loses the uniform JSON shape, which is the reason the
/// rest of this module exists.
async fn quick_error() -> Result<&'static str, (StatusCode, &'static str)> {
    Err((StatusCode::IM_A_TEAPOT, "short and simple — and not machine readable\n"))
}

/// GET /error-response — `axum::response::ErrorResponse`.
///
/// What it does: `ErrorResponse` can be built from ANY `IntoResponse` error
/// via `?`, so one function can mix error types without a shared enum.
/// Why it matters: handy glue for small handlers; logging is on you, and the
/// error types stay erased — prefer a real enum for public APIs.
async fn error_response_demo() -> Result<String, ErrorResponse> {
    let n: i32 = "12".parse().map_err(|_| (StatusCode::BAD_REQUEST, "bad number"))?;
    if n > 10 {
        Err(AppError::BadRequest(format!("{n} is above ten")))?;
    }
    Ok("not reached".to_string())
}

// ============================================================================
// LESSON 8: Panics and an error-logging middleware
// ============================================================================

/// A small value stored in the response's extensions.
///
/// What it does: carries the status and message of an `AppError`.
/// Why it matters: extensions are invisible to clients but visible to
/// middleware — the cleanest way to log errors in ONE place instead of in
/// every handler.
#[derive(Clone)]
struct ErrorInfo {
    status: u16,
    message: String,
}

/// Logs every response that carries an `ErrorInfo`.
///
/// What it does: runs the inner stack, then peeks at the response extensions.
/// Why it matters: handlers only `Err(..)`; observability lives here
/// (Module 37 swaps `eprintln!` for `tracing`).
async fn log_errors(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    if let Some(info) = response.extensions().get::<ErrorInfo>() {
        eprintln!("[error] {method} {path} -> {} ({})", info.status, info.message);
    }
    response
}

/// Turns a panic payload into the standard problem response.
///
/// What it does: logs the panic text server-side, answers `AppError::Internal`.
/// Why it matters: without `CatchPanicLayer` a panic drops the connection and
/// the client sees an empty reply. Panics are bugs, not error handling — use
/// `Result` for expected failures.
fn panic_to_problem(payload: Box<dyn Any + Send + 'static>) -> Response {
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string());
    eprintln!("[panic] {text}");
    AppError::Internal.into_response()
}

/// GET /panic — always panics.
async fn always_panics() -> String {
    let numbers: Vec<u8> = Vec::new();
    // Indexing an empty Vec panics; the layer catches it.
    let first = numbers[0];
    format!("unreachable: {first}")
}

// ============================================================================
// LESSON 9: BUILD YOUR OWN error flavor and rejection
// ============================================================================
//
// `AppError` is an enum: great when failures are a closed set. When you
// instead want call-site flexibility, build a struct with constructors.

/// A struct-style API error: status + stable machine code + message.
///
/// What it does: `ApiError::new(StatusCode::CONFLICT, "order_locked", "...")`
/// or a shortcut constructor. Why it matters: the `code` string is what
/// front-end teams switch on; it never changes even if wording does.
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }

    fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", format!("{what} was not found"))
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(serde_json::json!({ "code": self.code, "message": self.message }))).into_response()
    }
}

/// GET /custom/orders/{id} — the builder-style errors in use.
async fn custom_order(Path(id): Path<u32>) -> Result<Json<serde_json::Value>, ApiError> {
    match id {
        0 => Err(ApiError::bad_request("order ids start at 1")),
        13 => Err(ApiError::new(StatusCode::CONFLICT, "order_locked", "order 13 is locked by another user")),
        1..=3 => Ok(Json(serde_json::json!({ "id": id, "state": "shipped" }))),
        _ => Err(ApiError::not_found(&format!("order {id}"))),
    }
}

/// A custom JSON extractor whose rejection is `ApiError`.
///
/// What it does: wraps `axum::Json<T>` and converts ITS rejection into the
/// app's own error (instead of using `WithRejection` at every call site).
/// Why it matters: handlers write `ApiJson<T>` once and every body error in
/// the API has the same shape. Module 09 shows the derive-macro version.
struct ApiJson<T>(T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(ApiJson(value)),
            Err(rejection) => Err(ApiError::new(
                rejection.status(),
                "invalid_json",
                rejection.body_text(),
            )),
        }
    }
}

#[derive(Deserialize)]
struct CustomBody {
    name: String,
}

/// POST /custom/body {"name":"x"} — try bad JSON and a missing field.
async fn custom_body(ApiJson(body): ApiJson<CustomBody>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "hello": body.name }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route("/parse/{text}", get(parse_number))
            .route("/custom/orders/{id}", get(custom_order))
            .route("/custom/body", post(custom_body))
            .fallback(global_not_found)
    }

    async fn call(request: axum::http::Request<Body>) -> (StatusCode, String) {
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn parse_error_becomes_problem_json() {
        let (status, body) = call(axum::http::Request::get("/parse/abc").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("invalid-request"));
    }

    #[tokio::test]
    async fn fallback_names_the_missing_route() {
        let (status, body) = call(axum::http::Request::get("/nope").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("/nope"));
    }

    #[tokio::test]
    async fn api_error_uses_stable_codes() {
        let (status, body) = call(axum::http::Request::get("/custom/orders/13").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("order_locked"));
    }

    #[tokio::test]
    async fn api_json_rejection_is_custom() {
        let request = axum::http::Request::post("/custom/body")
            .header("content-type", "application/json")
            .body(Body::from("{bad"))
            .unwrap();
        let (status, body) = call(request).await;
        assert!(status.is_client_error());
        assert!(body.contains("invalid_json"));
    }
}
