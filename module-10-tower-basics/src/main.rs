//! Module 10: Tower fundamentals.
//! Topics: what a `Service` is (a function from request to future of response),
//! what a `Layer` is (a function from service to service), writing both by
//! hand, `ServiceBuilder`, the **layer order rule** (and why `Router::layer`
//! and `ServiceBuilder` read in opposite directions), `layer` vs
//! `route_layer`, built-in tower layers (timeout, concurrency limit, load
//! shed) with `HandleErrorLayer`, and `ServiceExt::oneshot` — a `Router` IS a
//! `Service`, so you can call it like a function.
//! Run: cargo run -p module-10-tower-basics   (port 3010)
//!
//! ## Lesson Reading Guide
//!
//! Axum is a thin layer over Tower. Everything in Modules 11-12 (middleware,
//! `tower-http`) is a Tower layer. This module is the one place where you
//! write the raw traits, so that later nothing is magic.
//!
//! - Lesson 1: `Service` by hand — `poll_ready` and `call`
//! - Lesson 2: `Layer` by hand — a generic `LogLayer` that wraps ANY service
//! - Lesson 3: the layer-order lab — `Router::layer` vs `ServiceBuilder`
//! - Lesson 4: a `ServiceBuilder` stack of built-in layers (timeout, limit, shed)
//! - Lesson 5: `layer` vs `route_layer` — does the fallback get the layer?
//! - Lesson 6: a `Router` is a `Service` — calling it with `oneshot`
//!
//! The mental model in one picture (request goes in, response comes out):
//!
//! ```text
//!           request  ─►  Layer C ─► Layer B ─► Layer A ─► handler
//!           response ◄─  Layer C ◄─ Layer B ◄─ Layer A ◄─ handler
//!   Router::new().route(..).layer(A).layer(B).layer(C)     // LAST added = OUTERMOST
//!   ServiceBuilder::new().layer(C).layer(B).layer(A)       // FIRST listed = OUTERMOST
//! ```

use std::{
    convert::Infallible,
    future::{ready, Future, Ready},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    error_handling::HandleErrorLayer,
    extract::{Path, Request},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::get,
    BoxError, Router,
};
use tower::{limit::GlobalConcurrencyLimitLayer, Layer, Service, ServiceBuilder, ServiceExt};

// ============================================================================
// LESSON 1: Service by hand
// ============================================================================

/// A `Service<Request>` is "something that turns a request into a response,
/// asynchronously".
///
/// What it does: answers every request with the path it received.
/// Why it matters: the trait has exactly two methods.
/// - `poll_ready` — "can you take a request right now?" (back-pressure; most
///   services just say yes).
/// - `call` — "here is the request; give me a future of the response".
///
/// A handler is a service with extractors bolted on; a `Router` is a service
/// that picks between services. The associated types are the whole contract:
/// `Response`, `Error` and the `Future` that produces `Result<Response, Error>`.
#[derive(Clone)]
struct EchoPathService;

impl Service<Request> for EchoPathService {
    type Response = Response;
    // `Infallible` = "this service never fails" — which Axum requires of routes.
    type Error = Infallible;
    // A future that is already complete; no boxing needed for simple services.
    type Future = Ready<Result<Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let body = format!("EchoPathService saw path '{}'\n", request.uri().path());
        ready(Ok((StatusCode::OK, body).into_response()))
    }
}

// ============================================================================
// LESSON 2: Layer by hand — a log layer that wraps ANY service
// ============================================================================

/// A `Layer<S>` is "a function from a service to a (wrapping) service".
///
/// What it does: `LogLayer::layer(inner)` returns a `LogService` that holds
/// the inner service.
/// Why it matters: this is the entire idea of middleware: take the inner
/// service, return one that does something before and after calling it.
/// `ServiceBuilder`, `Router::layer` and every `tower-http` layer only compose
/// values of this shape.
#[derive(Clone)]
struct LogLayer {
    label: &'static str,
}

impl<S> Layer<S> for LogLayer {
    type Service = LogService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        LogService { inner, label: self.label }
    }
}

/// The wrapping service created by [`LogLayer`].
///
/// What it does: records the start time, calls the inner service, then logs
/// method + path + status + elapsed and stamps `x-log-label` on the response.
/// Why it matters: the generic bounds are the standard recipe you will copy
/// for any custom layer:
/// - `S: Service<Request, Response = Response>` — the inner service speaks
///   Axum requests/responses.
/// - `S: Clone + Send + 'static` and `S::Future: Send + 'static` — Axum spawns
///   a task per connection, so everything must be sendable.
/// - The returned future is boxed because it contains an `.await` on the
///   inner future and a closure over local data.
#[derive(Clone)]
struct LogService<S> {
    inner: S,
    label: &'static str,
}

impl<S> Service<Request> for LogService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Back-pressure passes straight through to the inner service.
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        // The classic clone-and-swap: `call` takes `&mut self` but the future
        // outlives the borrow, so we move a READY clone into the future and
        // keep a fresh clone for the next request.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let label = self.label;
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let started = Instant::now();

        Box::pin(async move {
            let mut response = inner.call(request).await?;
            println!("[{label}] {method} {path} -> {} in {:?}", response.status(), started.elapsed());
            response.headers_mut().insert("x-log-label", HeaderValue::from_static(label));
            Ok(response)
        })
    }
}

// ============================================================================
// LESSON 3: The layer-order lab
// ============================================================================

/// What the request carried through the layers, in the order it entered them.
/// Stored in the request extensions so the handler can print it.
#[derive(Clone, Default)]
struct EntryTrace(Vec<&'static str>);

/// A layer that only records "I was here" — on the way in (request
/// extension) and on the way out (response header).
///
/// What it does: appends its name to `EntryTrace` before calling the inner
/// service, then appends its name to the `x-exit-order` response header after.
/// Why it matters: with three of these stacked you SEE the order — no theory
/// needed. Request path = outermost to innermost; response path = the exact
/// reverse.
#[derive(Clone)]
struct TagLayer(&'static str);

impl<S> Layer<S> for TagLayer {
    type Service = TagService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TagService { inner, tag: self.0 }
    }
}

#[derive(Clone)]
struct TagService<S> {
    inner: S,
    tag: &'static str,
}

impl<S> Service<Request> for TagService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let tag = self.tag;

        // Request side: append to the shared trace.
        let mut trace = request.extensions_mut().remove::<EntryTrace>().unwrap_or_default();
        trace.0.push(tag);
        request.extensions_mut().insert(trace);

        Box::pin(async move {
            let mut response = inner.call(request).await?;
            // Response side: append to the exit-order header.
            let exit = match response.headers().get("x-exit-order").and_then(|v| v.to_str().ok()) {
                Some(previous) => format!("{previous} > {tag}"),
                None => tag.to_string(),
            };
            if let Ok(value) = HeaderValue::from_str(&exit) {
                response.headers_mut().insert("x-exit-order", value);
            }
            Ok(response)
        })
    }
}

/// Prints the order in which the request entered the layers.
async fn show_entry_order(request: Request) -> String {
    let trace = request.extensions().get::<EntryTrace>().cloned().unwrap_or_default();
    format!("request entered: {}\n(the response header x-exit-order shows the way out)\n", trace.0.join(" > "))
}

/// `Router::layer` — LAST added is OUTERMOST.
///
/// What it does: adds A, then B, then C.
/// Why it matters: each `.layer(x)` wraps everything added before it, so the
/// last call ends up on the outside and sees the request FIRST. Expected
/// entry order: C > B > A. This surprises everyone once.
fn order_router_style() -> Router {
    Router::new()
        .route("/", get(show_entry_order))
        .layer(TagLayer("A"))
        .layer(TagLayer("B"))
        .layer(TagLayer("C"))
}

/// `ServiceBuilder` — FIRST listed is OUTERMOST.
///
/// What it does: lists A, B, C top to bottom.
/// Why it matters: `ServiceBuilder` reads in execution order, so the stack
/// reads like a pipeline. Expected entry order: A > B > C. Prefer it whenever
/// you stack more than one layer (the Axum docs recommend it for that reason).
fn order_builder_style() -> Router {
    Router::new().route("/", get(show_entry_order)).layer(
        ServiceBuilder::new()
            .layer(TagLayer("A"))
            .layer(TagLayer("B"))
            .layer(TagLayer("C")),
    )
}

// ============================================================================
// LESSON 4: A ServiceBuilder stack of built-in layers
// ============================================================================

/// GET /stack/slow/{ms} — sleeps `ms` milliseconds.
///
/// What it does: lets you trigger each protective layer on purpose.
/// Why it matters: the stack below caps time (300 ms) and concurrency (2 at a
/// time, 1 waiting is not allowed — extra requests are shed).
async fn slow(Path(ms): Path<u64>) -> String {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    format!("finished after {ms} ms\n")
}

/// Turns the errors of the built-in layers into HTTP responses.
///
/// What it does: `Timeout` fails with `Elapsed`, `LoadShed` fails with
/// `Overloaded`; both are `BoxError`s, not responses.
/// Why it matters: Axum routes must be infallible, so any fallible layer
/// needs a `HandleErrorLayer` ABOVE it (listed earlier in `ServiceBuilder`).
/// This is the same trick as Module 08's timeout lesson.
async fn handle_stack_error(error: BoxError) -> (StatusCode, String) {
    if error.is::<tower::timeout::error::Elapsed>() {
        (StatusCode::GATEWAY_TIMEOUT, "timed out (tower::timeout)\n".to_string())
    } else if error.is::<tower::load_shed::error::Overloaded>() {
        (StatusCode::SERVICE_UNAVAILABLE, "shed: too many requests in flight (tower::load_shed)\n".to_string())
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, format!("unhandled service error: {error}\n"))
    }
}

fn stack_router() -> Router {
    Router::new().route("/slow/{ms}", get(slow)).layer(
        // Listed top to bottom = outermost to innermost.
        ServiceBuilder::new()
            .layer(HandleErrorLayer::new(handle_stack_error)) // catches everything below
            .load_shed() // fail fast instead of queueing when the limiter is full
            // At most 2 requests running at once. GLOBAL on purpose: a plain
            // `.concurrency_limit(2)` creates a NEW semaphore every time Axum
            // builds the route from its handler (once per request for a
            // `Router` that was never given `.with_state(..)`), so it would
            // limit nothing. `GlobalConcurrencyLimitLayer` owns ONE semaphore
            // that every copy of the service shares.
            .layer(GlobalConcurrencyLimitLayer::new(2))
            .timeout(Duration::from_millis(300)), // each request gets 300 ms
    )
}

// ============================================================================
// LESSON 5: layer vs route_layer
// ============================================================================

/// Stamps `x-stamped: yes` on every response it sees.
///
/// What it does: a tiny layer built with `tower::util::MapResponseLayer`
/// (a ready-made layer that maps the response with a closure).
/// Why it matters: you do not always need a custom struct — `tower::util`
/// has `MapRequestLayer`, `MapResponseLayer`, `MapErrLayer`, `AndThenLayer`...
fn stamp() -> tower::util::MapResponseLayer<fn(Response) -> Response> {
    fn add_stamp(mut response: Response) -> Response {
        response.headers_mut().insert("x-stamped", HeaderValue::from_static("yes"));
        response
    }
    tower::util::MapResponseLayer::new(add_stamp as fn(Response) -> Response)
}

async fn scoped_hit() -> &'static str {
    "a matched route\n"
}

async fn scoped_fallback() -> (StatusCode, &'static str) {
    (StatusCode::NOT_FOUND, "this router's fallback\n")
}

/// `.layer(..)` wraps the WHOLE router, fallback included.
fn layer_router() -> Router {
    Router::new().route("/hit", get(scoped_hit)).fallback(scoped_fallback).layer(stamp())
}

/// `.route_layer(..)` wraps ONLY the routes that exist, so a miss falls
/// through to the fallback WITHOUT passing the layer.
///
/// Why it matters: auth layers belong on `route_layer` — otherwise a request
/// to an unknown path is rejected with 401 instead of 404, leaking nothing
/// but confusing clients. Note the rule: `route_layer` must be called after
/// the routes it should cover.
fn route_layer_router() -> Router {
    Router::new().route("/hit", get(scoped_hit)).route_layer(stamp()).fallback(scoped_fallback)
}

// ============================================================================
// LESSON 6: A Router is a Service
// ============================================================================

/// The inner app: `/double/{n}` answers `n * 2`.
fn inner_app() -> Router {
    Router::new().route(
        "/double/{n}",
        get(|Path(n): Path<i64>| async move { Json(serde_json::json!({ "n": n, "doubled": n * 2 })) }),
    )
}

/// GET /as-service/{n} — calls ANOTHER router like a function.
///
/// What it does: builds a `Request`, hands it to `inner_app().oneshot(..)` and
/// returns the response untouched.
/// Why it matters: `oneshot` = "wait until the service is ready, call it once,
/// give me the future". It is how every Axum test works (Module 36), and how
/// you compose apps without opening a socket. Because routers are services,
/// `tower::ServiceExt` methods (`oneshot`, `map_response`, `boxed_clone`...)
/// work on them directly.
async fn as_service(Path(n): Path<i64>) -> Response {
    let request = match Request::builder().uri(format!("/double/{n}")).body(Body::empty()) {
        Ok(request) => request,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match inner_app().oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {}, // Infallible: this arm cannot exist at runtime
    }
}

// ============================================================================
// Wiring
// ============================================================================

async fn dashboard() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "module": "10 Tower fundamentals",
        "lessons": [
            "GET /raw-service              Lesson 1: hand-written Service (route_service)",
            "GET /logged/hello             Lesson 2: hand-written LogLayer (see console + x-log-label)",
            "GET /order/router             Lesson 3: Router::layer A,B,C  => enters C > B > A",
            "GET /order/builder            Lesson 3: ServiceBuilder A,B,C => enters A > B > C",
            "GET /stack/slow/{ms}          Lesson 4: timeout 300ms, concurrency 2, load shed",
            "GET /layer/hit|missing        Lesson 5: .layer stamps hit AND missing",
            "GET /route-layer/hit|missing  Lesson 5: .route_layer stamps ONLY hit",
            "GET /as-service/{n}           Lesson 6: a Router called with oneshot"
        ]
    }))
}

/// Builds the whole app (also used by the tests).
fn build_app() -> Router {
    let logged = Router::new()
        .route("/hello", get(|| async { "hello from behind LogLayer\n" }))
        .layer(LogLayer { label: "log-layer" });

    Router::new()
        .route("/", get(dashboard))
        // Lesson 1: mount a hand-written Service on one path.
        .route_service("/raw-service", EchoPathService)
        // Lesson 2
        .nest("/logged", logged)
        // Lesson 3
        .nest("/order/router", order_router_style())
        .nest("/order/builder", order_builder_style())
        // Lesson 4
        .nest("/stack", stack_router())
        // Lesson 5
        .nest("/layer", layer_router())
        .nest("/route-layer", route_layer_router())
        // Lesson 6
        .route("/as-service/{n}", get(as_service))
}

#[tokio::main]
async fn main() {
    let port = std::env::var("AXUM_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3010);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("could not bind port {port}: {error}"));

    println!("Module 10 (Tower fundamentals) listening on http://127.0.0.1:{port}");
    println!("Try it:  curl -si http://127.0.0.1:{port}/order/router");

    axum::serve(listener, build_app()).await.expect("server stopped unexpectedly");
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get_path(path: &str) -> Response {
        build_app()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn router_layer_last_added_is_outermost() {
        let response = get_path("/order/router").await;
        assert_eq!(response.headers()["x-exit-order"], "A > B > C");
        assert!(text(response).await.contains("C > B > A"));
    }

    #[tokio::test]
    async fn service_builder_first_listed_is_outermost() {
        let response = get_path("/order/builder").await;
        assert_eq!(response.headers()["x-exit-order"], "C > B > A");
        assert!(text(response).await.contains("A > B > C"));
    }

    #[tokio::test]
    async fn hand_written_layer_stamps_response() {
        let response = get_path("/logged/hello").await;
        assert_eq!(response.headers()["x-log-label"], "log-layer");
    }

    #[tokio::test]
    async fn hand_written_service_answers() {
        let response = get_path("/raw-service").await;
        assert!(text(response).await.contains("/raw-service"));
    }

    #[tokio::test]
    async fn timeout_becomes_504() {
        let response = get_path("/stack/slow/1000").await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let fast = get_path("/stack/slow/10").await;
        assert_eq!(fast.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn load_shed_rejects_requests_beyond_the_concurrency_limit() {
        let app = build_app();
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let app = app.clone();
            tasks.push(tokio::spawn(async move {
                let request = Request::get("/stack/slow/150").body(Body::empty()).unwrap();
                app.oneshot(request).await.unwrap().status()
            }));
        }
        let mut statuses = Vec::new();
        for task in tasks {
            statuses.push(task.await.unwrap());
        }
        let ok = statuses.iter().filter(|s| **s == StatusCode::OK).count();
        let shed = statuses.iter().filter(|s| **s == StatusCode::SERVICE_UNAVAILABLE).count();
        assert_eq!(ok, 2, "{statuses:?}");
        assert_eq!(shed, 4, "{statuses:?}");
    }

    #[tokio::test]
    async fn route_layer_skips_the_fallback_but_layer_does_not() {
        assert!(get_path("/layer/hit").await.headers().contains_key("x-stamped"));
        assert!(get_path("/layer/missing").await.headers().contains_key("x-stamped"));
        assert!(get_path("/route-layer/hit").await.headers().contains_key("x-stamped"));
        let miss = get_path("/route-layer/missing").await;
        assert_eq!(miss.status(), StatusCode::NOT_FOUND);
        assert!(!miss.headers().contains_key("x-stamped"));
    }

    #[tokio::test]
    async fn router_is_a_service() {
        let response = get_path("/as-service/21").await;
        assert!(text(response).await.contains("\"doubled\":42"));
    }
}
