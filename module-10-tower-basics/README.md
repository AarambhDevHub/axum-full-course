# Module 10 - Tower Fundamentals

## What You'll Learn

- What a Tower **`Service`** is: an async function from a request to a response, with a `poll_ready` step for back-pressure
- What a **`Layer`** is: a function from one service to another service (it *wraps* a service)
- Why an Axum **`Router` is a `Service`** — and why that means Axum's middleware, `tower-http` and your own layers all fit together
- Writing both traits **by hand**: `EchoPathService` and a generic `LogLayer` that wraps *any* service
- `ServiceBuilder` and the **layer order rule** — `Router::layer` and `ServiceBuilder` read in opposite directions
- Built-in Tower layers: `timeout`, `concurrency_limit`, `load_shed`, `map_response`, and `HandleErrorLayer` to turn their errors into HTTP responses
- `layer` vs `route_layer`: does the fallback (the 404 handler) get the layer?
- `ServiceExt::oneshot`: calling a `Router` like a function — the basis of every test in this course

## Prerequisites

- Modules 03 (handlers and responses) and 04 (routing)

## How to Run

```bash
cargo run -p module-10-tower-basics
cargo test -p module-10-tower-basics        # 8 tests, no server needed
```

This module listens on **http://127.0.0.1:3010** (set `AXUM_PORT` to change it).

## Endpoints

| Method | Path | Status | What it shows |
|--------|------|--------|---------------|
| GET | `/` | 200 | Dashboard (plain text) |
| GET | `/raw-service` | 200 | Lesson 1: a hand-written `Service`, mounted with `route_service` |
| GET | `/logged/hello` | 200 | Lesson 2: hand-written `LogLayer` (console line + `x-log-label` header) |
| GET | `/order/router` | 200 | Lesson 3: `Router::layer` A, B, C — enters `C > B > A` |
| GET | `/order/builder` | 200 | Lesson 3: `ServiceBuilder` A, B, C — enters `A > B > C` |
| GET | `/stack/slow/{ms}` | 200 / 503 / 504 | Lesson 4: timeout 300 ms, at most 2 at once, extra requests are shed |
| GET | `/layer/hit`, `/layer/anything-else` | 200 / 404 | Lesson 5: `.layer` stamps the match **and** the fallback |
| GET | `/route-layer/hit`, `/route-layer/anything-else` | 200 / 404 | Lesson 5: `.route_layer` stamps **only** the match |
| GET | `/as-service/{n}` | 200 | Lesson 6: a handler that calls another `Router` with `oneshot` |

> Nested `/` routes live at the prefix **without** a trailing slash: use `/order/router`,
> not `/order/router/` (that is a 404 — Module 04 explained why).

## Key Concepts

### Service: a request goes in, a future of a response comes out

```rust
pub trait Service<Request> {
    type Response;
    type Error;
    type Future: Future<Output = Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>>;
    fn call(&mut self, request: Request) -> Self::Future;
}
```

- `poll_ready` answers "can you take one more request *right now*?". Most services say "yes" immediately;
  a concurrency limiter says "no" until a slot frees up. That is **back-pressure**.
- `call` does the work. Rule: only call it after `poll_ready` returned `Ready`.
- `Error = Infallible` means "this service never fails" — every Axum route is like this, because
  failures are turned into responses.

### Layer: wrap one service in another

```rust
pub trait Layer<S> {
    type Service;
    fn layer(&self, inner: S) -> Self::Service;
}
```

A layer is a *factory* for a wrapper. The wrapper does something before calling the inner service,
after it, or instead of it. Because a layer is generic over `S`, one `LogLayer` works on a handler, a
`Router`, a file server — anything that is a `Service`.

### Why a Router is a Service

`Router` implements `Service<Request>`. That single fact is why:

- `axum::serve(listener, router)` works (it needs a service),
- `tower::ServiceExt::oneshot` can drive a router in a test,
- `tower-http` layers (Module 12) apply to routers without any Axum-specific code,
- you can mount any foreign service with `route_service` / `nest_service`.

### The layer order rule (the most useful thing in this module)

```text
          request  ─►  Layer C ─► Layer B ─► Layer A ─► handler
          response ◄─  Layer C ◄─ Layer B ◄─ Layer A ◄─ handler

Router::new().route(..).layer(A).layer(B).layer(C)      // LAST added  = OUTERMOST
ServiceBuilder::new().layer(C).layer(B).layer(A)        // FIRST listed = OUTERMOST
```

`Router::layer` wraps what already exists, so each new layer goes on the outside. `ServiceBuilder`
reads top-to-bottom in the order a request travels. **Prefer `ServiceBuilder` when you stack more than
one layer** — the order on the page is the order of execution.

### layer vs route_layer

| | `Router::layer` | `Router::route_layer` |
|---|---|---|
| wraps matched routes | yes | yes |
| wraps the fallback (404 handler) | **yes** | **no** |
| use it for | logging, timeouts, headers on everything | auth guards (a 404 should not demand a login) |

### HandleErrorLayer: fallible layers need a home

`timeout` fails with `Elapsed`; `load_shed` fails with `Overloaded`. Axum routes must be infallible, so
any fallible layer needs a `HandleErrorLayer` **listed above it** that maps the error to a response:

```rust
ServiceBuilder::new()
    .layer(HandleErrorLayer::new(handle_stack_error)) // catches everything below
    .load_shed()                                      // full? fail fast (503) instead of queueing
    .layer(GlobalConcurrencyLimitLayer::new(2))       // at most 2 at once
    .timeout(Duration::from_millis(300));             // each request gets 300 ms
```

## Working Examples

### Lesson 1 — a Service by hand (`EchoPathService`)

About 25 lines: `poll_ready` returns `Ready`, `call` returns an already-complete future holding a text
body with the request path. Mounted with `route_service("/raw-service", EchoPathService)` — a service is
not a handler, so it goes through the `*_service` methods.

### Lesson 2 — a Layer by hand (`LogLayer` / `LogService<S>`)

`LogLayer::layer` returns `LogService<S>`. Its `call` prints the method, path, status and duration and adds
an `x-log-label` response header. Two details worth reading in the source:

- **clone-and-swap**: `let clone = self.inner.clone(); let mut inner = std::mem::replace(&mut self.inner, clone);`
  The instance that was made *ready* must be the one that is called; the clone becomes the new spare.
- the returned future is boxed (`Pin<Box<dyn Future + Send>>`) because it contains the inner future *and* our
  code after it. (`tower::util::BoxFuture`-style; Module 44 shows the hand-rolled enum alternative.)

### Lesson 3 — the order lab

Three tiny layers A, B, C each push their letter into a request extension (`EntryTrace`) on the way in and
append to an `x-exit-order` header on the way out. The same stack is built both ways:

```text
/order/router   -> entered:  C > B > A     header x-exit-order: A > B > C
/order/builder  -> entered:  A > B > C     header x-exit-order: C > B > A
```

### Lesson 4 — a ServiceBuilder stack of built-ins

`/stack/slow/{ms}` sleeps `ms` milliseconds. The stack gives it a 300 ms budget and room for only two
concurrent requests; a third simultaneous request is rejected at once with `503` rather than queueing.

> **Gotcha worth remembering:** use `GlobalConcurrencyLimitLayer`, not `.concurrency_limit(n)`, on a
> `Router`. A `Router` that was never given `.with_state(..)` builds its routes from the handlers *per
> request*, and `ConcurrencyLimitLayer` creates a **new** semaphore every time `layer()` is called — so
> the limit would silently limit nothing. The `Global` variant owns one shared semaphore. There is a test
> (`load_shed_rejects_requests_beyond_the_concurrency_limit`) that fires six requests at once and expects
> exactly 2 × `200` and 4 × `503`.

### Lesson 5 — layer vs route_layer

Two identical routers (`/hit` plus a fallback) with the same `stamp()` layer
(`tower::util::MapResponseLayer`, a ready-made "change the response" layer). Only `.layer` stamps the 404.

### Lesson 6 — a Router is a Service

`as_service` builds a small inner router and calls it with `inner.oneshot(request).await` — no network, no
port. This is exactly what the tests in every module do.

## Build Your Own: a custom Layer

The recipe, in the order you write it:

1. A **layer struct** holding configuration (`LogLayer { label: &'static str }`).
2. A **service struct** generic over the inner service (`LogService<S> { inner: S, label: .. }`).
3. `impl<S> Layer<S> for LogLayer { type Service = LogService<S>; fn layer(..) }`.
4. `impl<S> Service<Request> for LogService<S> where S: Service<Request, Response = Response> + Clone + Send + 'static, S::Future: Send` — forward `poll_ready`, do your work in `call`.
5. Use it: `router.layer(LogLayer::new("my-label"))` or inside a `ServiceBuilder`.

When is this worth it? When you publish a reusable library, or you need `poll_ready` (back-pressure).
For everything else, the function form in **Module 11** (`from_fn`) is about 10 lines instead of 40.

## Try It

```bash
cargo run -p module-10-tower-basics

# Lesson 1 and 2
curl -s http://127.0.0.1:3010/raw-service
curl -si http://127.0.0.1:3010/logged/hello          # see x-log-label; the console prints a log line

# Lesson 3: order of execution
curl -si http://127.0.0.1:3010/order/router          # body: C > B > A, header x-exit-order: A > B > C
curl -si http://127.0.0.1:3010/order/builder         # body: A > B > C, header x-exit-order: C > B > A

# Lesson 4: timeout and shedding
curl -s  http://127.0.0.1:3010/stack/slow/10         # 200
curl -si http://127.0.0.1:3010/stack/slow/1000       # 504 timed out
for i in 1 2 3 4; do curl -s -o /dev/null -w "%{http_code} " http://127.0.0.1:3010/stack/slow/200 & done; wait; echo
                                                     # two 200 and two 503

# Lesson 5: layer vs route_layer
curl -si http://127.0.0.1:3010/layer/nope | grep -i x-stamped        # x-stamped: yes (the 404 got it)
curl -si http://127.0.0.1:3010/route-layer/nope | grep -ci x-stamped # 0 (the 404 did not)

# Lesson 6
curl -s http://127.0.0.1:3010/as-service/5           # {"doubled":10,"n":5}
```

## Common Mistakes

| Mistake | What happens | Fix |
|---|---|---|
| Reading `Router::layer` order like `ServiceBuilder` | layers run in the opposite order to what you expect | last `.layer` is outermost; use `ServiceBuilder` to read top-to-bottom |
| Forgetting `HandleErrorLayer` above `timeout` | compile error: the error type is not `Infallible` | add `HandleErrorLayer::new(handler)` as the first layer of the builder |
| Putting `HandleErrorLayer` *below* the fallible layer | the same compile error — it only catches layers beneath it | list it first (outermost) |
| Using `.concurrency_limit(n)` per route | the limit silently does nothing (new semaphore per request) | `GlobalConcurrencyLimitLayer`, or create one layer value and `.clone()` it |
| Calling `self.inner.call(..)` without clone-and-swap | "future must be `'static`" or calling a service that was never made ready | `let clone = self.inner.clone(); let mut inner = std::mem::replace(&mut self.inner, clone);` |
| Using `.layer` for an auth guard | unknown URLs answer `401` instead of `404` | `route_layer` for guards |
| Requesting `/order/router/` | 404 | the nested `/` route is `/order/router` |

## Exercises

1. Add a layer D to the order lab and predict the entry and exit order before you run it.
2. Change `LogLayer` so it also logs the `content-length` of the response, then make the label configurable from an env var.
3. Add `.layer(RequestBodyLimitLayer::new(..))` ideas from Module 12 *inside* the ServiceBuilder stack — where in the order must it go to count before the timeout?
4. Replace `load_shed()` with a plain queue (remove it) and watch the same four-request loop: no 503s, but the slowest request now times out. Explain why.
5. Write `TimeoutLayer` yourself (a service that races `inner.call(..)` against `tokio::time::sleep`) and compare it with `tower::timeout`.
6. Add a unit test that mounts `EchoPathService` in a router and calls it with `oneshot` on a path containing a space.

Previous: [Module 09](../module-09-validation)

Next: Module 11 - Axum Middleware (coming soon — published with its video)
