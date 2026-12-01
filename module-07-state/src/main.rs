//! Module 07: Shared state.
//! Topics: the `State` extractor and `.with_state(...)`, one `AppState`,
//! `Arc<Mutex>` (std, short critical sections) vs `Arc<RwLock>` (tokio, safe
//! across `.await`), `FromRef` sub-states so handlers only see their slice,
//! `Extension` vs `State`, and trait objects (`Arc<dyn Trait>`) for
//! dependency injection.
//! Run: cargo run -p module-07-state   (port 3007)
//!
//! ## Lesson Reading Guide
//!
//! Module 02 let one handler own an `Arc<Mutex>`; this module makes data
//! *framework-owned*: build one `AppState`, attach it once with
//! `.with_state(...)`, and every handler reads its slice with
//! `State<T>` — the type decides what the handler sees. Read top to bottom
//! with the module running:
//!
//! - Lesson 1: the one shared `AppState` (with two lock flavors)
//! - Lesson 2: the counter — `State` + std `Mutex` (microsecond locks)
//! - Lesson 3: the todo store — `State` + tokio `RwLock` (held across awaits)
//! - Lesson 4: sub-states — `FromRef`, so handlers take `State<Config>` only
//! - Lesson 5: dependency injection with `Arc<dyn Greeter>`
//! - Lesson 6: `Extension` vs `State` (two sharing alleys, different uses)
//! - Lesson 7: more state tools — lock-free `AtomicU64`, the injected `Clock`,
//!   `tokio::sync::Mutex` held across an `.await`, a registry of trait objects
//! - Lesson 8: BUILD YOUR OWN — a state-aware custom extractor (`CurrentUser`
//!   built on `FromRef`), sub-routers typed `Router<AppState>`, and a
//!   swappable fake for tests (`cargo test -p module-07-state`)
//!
//! Everything here is in-memory on purpose (Module 14 puts a database behind
//! the same `AppState`).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{Extension, FromRef, FromRequestParts, Path, State},
    http::{request::Parts, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

// ============================================================================
// LESSON 1: The one shared AppState (two lock flavors, one Clone derive)
// ============================================================================

/// Configuration slice: a separate struct so handlers can take it alone.
///
/// What it does: holds values the server was born with (there is no
/// "environment" yet — that is Module 38).
/// Why it matters: Lesson 4 gives every handler the choice between carrying
/// the whole state and carrying just this slice. Small slices mean smaller
/// tests and clearer signatures.
#[derive(Clone)]
struct Config {
    app_name: &'static str,
    max_todos: u32,
}

/// The behavior each server wants from "someone who can greet".
///
/// What it does: one method, no state — exactly what data-object-mentality
/// avoids.
/// Why it matters: dyn-dispatch is the "plug any source in" pattern of the
/// course: Lesson 5 uses English; a translation module would bring Klingon
/// with zero changes to handlers.
trait Greeter: Send + Sync {
    fn greet(&self, name: &str) -> String;
}

struct EnglishGreeter;

impl Greeter for EnglishGreeter {
    fn greet(&self, name: &str) -> String {
        format!("Hello, {name}!")
    }
}

/// The whole module's state, built once in `main` and shared everywhere.
///
/// What it does: owns the counter (std `Mutex`), todos (tokio `RwLock`),
/// config, and the injected greeter.
/// Why it matters: the course's central pattern from here on: one state
/// struct, `Clone()`d by the framework at request start (cheap — the `Arc`s
/// inside are pointers, not data). Handlers reach their slice via the
/// appropriate `Arc::clone()` path.
#[derive(Clone)]
struct AppState {
    // std Mutex: plain, per-what-builders-use for microsecond critical
    // sections; NEVER lock across an `.await` (Module 39 lists the fix).
    counter: Arc<std::sync::Mutex<u64>>,
    // tokio RwLock: version that can be held ACROSS awaits without blocking
    // the runtime; ALSO read/reader-mode for many readers. Learning habit:
    // std Mutex = conservative "whole process" control; tokio RwLock =
    // async-friendly inside the runtime.
    todos: Arc<RwLock<HashMap<u32, String>>>,
    // n.b. `RwLock` == multiple readers OR one writer; the todos map below
    // is small, so write-holes are rare in a lesson module.
    config: Config,
    // Tiny lesson-grade DI: any `Greeter` fits. The explicit `+ Send + Sync`
    // bound is what Rust requires for cross-request-safe sharing; the
    // Template trait objects of module 15 grow more methods.
    greeter: Arc<dyn Greeter>,
    // Lesson 7: lock-free counter. Atomics need no lock at all for a single
    // number; reach for them before Mutex when the data is one integer.
    hits: Arc<AtomicU64>,
    // Lesson 7: a "clock" behind a trait so tests can freeze time.
    clock: Arc<dyn Clock>,
    // Lesson 7: tokio Mutex — its guard CAN be held across `.await`.
    journal: Arc<tokio::sync::Mutex<Vec<String>>>,
    // Lesson 7: several implementations of one trait, chosen by key.
    greeters: Arc<HashMap<&'static str, Arc<dyn Greeter>>>,
    // Lesson 8: read-only lookup used by the custom `CurrentUser` extractor.
    users: Arc<UserDirectory>,
}

// ============================================================================
// LESSON 2: Counter — State + std Mutex (the Module 02 Arc, now chained)
// ============================================================================

/// The entry point: build state once, attach it once with `.with_state`.
///
/// What it does: builds `AppState`, registers routes, `.with_state(state)`
/// just before serve, binds port 3007.
/// Why it matters: `.with_state(...)` *finalizes* the Router: every handler
/// type-checks its own `State<T>` against what you attach. Wrong T gives
/// clear compile errors; missing with_state also fails to compile. This is
/// Axum's single most Rust-y moment, and it repeats in every later module.
#[tokio::main]
async fn main() {
    let port = std::env::var("AXUM_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3007);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("could not bind port {port}: {error}"));

    println!("Module 07 (Shared state) listening on http://127.0.0.1:{port}");
    println!("Try it:  curl -s http://127.0.0.1:{port}/counter");

    axum::serve(listener, build_app(production_state()))
        .await
        .expect("server stopped unexpectedly");
}

/// The state the real server runs with.
///
/// What it does: builds every shared piece once.
/// Why it matters: tests build a DIFFERENT state with the same struct (see
/// the `tests` module) — that is the payoff of injecting dependencies instead
/// of reaching for globals.
fn production_state() -> AppState {
    let mut greeters: HashMap<&'static str, Arc<dyn Greeter>> = HashMap::new();
    greeters.insert("en", Arc::new(EnglishGreeter));
    greeters.insert("hi", Arc::new(HindiGreeter));
    greeters.insert("es", Arc::new(SpanishGreeter));

    AppState {
        counter: Arc::new(std::sync::Mutex::new(0_u64)),
        todos: Arc::new(RwLock::new(HashMap::from([
            (1, "read the module".to_string()),
            (2, "run the curl commands".to_string()),
        ]))),
        config: Config { app_name: "axum-course", max_todos: 5 },
        greeter: Arc::new(EnglishGreeter),
        hits: Arc::new(AtomicU64::new(0)),
        clock: Arc::new(SystemClock),
        journal: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        greeters: Arc::new(greeters),
        users: Arc::new(UserDirectory::demo()),
    }
}

/// Builds the whole router for a given state.
///
/// What it does: registers every route, adds the Extension layer, then
/// `.with_state(state)` as the LAST step.
/// Why it matters: `.with_state` finalises the Router: until then it is
/// `Router<AppState>` ("still needs a state"). Sub-routers (see
/// `admin_routes`) are typed the same way and merged before the final call.
/// Returning a `Router<()>` from a function makes the app testable without
/// opening a socket.
fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        // Lesson 2: counter
        .route("/counter", get(read_counter).post(increment_counter))
        // Lesson 3: todos
        .route("/todos", get(list_todos).post(create_todo))
        .route("/todos/{id}", get(read_todo).delete(delete_todo))
        // Lesson 4: sub-state (FromRef) — this handler only sees Config.
        .route("/config", get(config_only))
        // Lesson 5: the injected trait object at work.
        .route("/greet/{name}", get(greet_with))
        // Lesson 6: Extension — the second sharing alley for comparison.
        .route("/extension", get(extension_value))
        // Lesson 7
        .route("/hits", get(count_hit))
        .route("/now", get(now_from_clock))
        .route("/journal", get(read_journal).post(write_journal))
        .route("/greet/{lang}/{name}", get(greet_in_language))
        // Lesson 8
        .route("/whoami", get(whoami))
        .merge(admin_routes())
        .layer(Extension(SharedLeftRight { who: "the lesson-6 layer".into() }))
        .with_state(state)
}

async fn dashboard() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "module": "07 Shared state",
        "lessons": [
            "GET|POST /counter      State + std Mutex",
            "GET|POST /todos        State + tokio RwLock",
            "GET|DELETE /todos/{id} same state, typed routes",
            "GET /config            State<Config> via FromRef",
            "GET /greet/{name}      Arc<dyn Greeter>",
            "GET /extension         Extension<> alternative",
            "GET /hits              AtomicU64 (lock-free)",
            "GET /now               Arc<dyn Clock> injected",
            "GET|POST /journal      tokio Mutex held across .await",
            "GET /greet/{lang}/{name} registry of Arc<dyn Greeter> (en|hi|es)",
            "GET /whoami            CUSTOM extractor CurrentUser (x-user: asha)",
            "GET /admin/summary     sub-router typed Router<AppState>"
        ]
    }))
}

/// GET /counter — read what the process has counted so far.
///
/// What it does: `State<AppState>` extracts a CLONE of the state (the Arcs
/// bump counts, the data is one allocation), locks the Mutex just long
/// enough to read.
/// Why it matters: this is the module-02 Arc-Mutex lesson amplified: instead
/// of one handler owning the counter, EVERY handler can. The way you type it
/// decides what you are willing to see: want only the counter? Lesson 4's
/// sub-state pattern buys that (here we keep the whole AppState for teach).
async fn read_counter(State(state): State<AppState>) -> Json<u64> {
    let current = *state.counter.lock().expect("counter lock recovered");
    Json(current)
}

/// POST /counter — increment and report the new number.
///
/// Why it matters: the ONLY-mutate lesson: a POST on State is the standard
/// learning move before modules 14+ move this job to a database with real
/// transactions (Module 14's transfer lesson). The Mutex stays the same; only
/// what it guards changes.
async fn increment_counter(State(state): State<AppState>) -> Json<u64> {
    let mut guard = state.counter.lock().expect("counter lock recovered");
    *guard += 1;
    Json(*guard)
}

// ============================================================================
// LESSON 3: Todos — State + tokio RwLock (awaiting INSIDE the lock)
// ============================================================================

/// The JSON body for creating a todo.
#[derive(Deserialize)]
struct TodoIn {
    title: String,
}

/// The view for each todo (id merged back in model-only fashion).
#[derive(Serialize)]
struct TodoOut {
    id: u32,
    title: String,
}

/// GET /todos — list everything the process remembers.
///
/// What it does: obtains a READ lock (tokio's RwLock) and maps the snapshot
/// out; observers never collide with each other.
/// Why it matters: this is the tokio-lock half of the module: a read held
/// across awaits, no blocking of the runtime. Since the map is tiny, either
/// rust lock would work — the lesson's job is when to know the difference:
/// parked threads and short std locks vs async locks held .await-safely.
async fn list_todos(State(state): State<AppState>) -> Json<Vec<TodoOut>> {
    let todos = state.todos.read().await;
    let mut list: Vec<TodoOut> = todos
        .iter()
        .map(|(id, title)| TodoOut { id: *id, title: title.clone() })
        .collect();
    list.sort_by_key(|todo| todo.id);
    Json(list)
}

/// POST /todos with `{"title": "..."}` — create one if the course allows.
///
/// What it does: read the config DIRECTLY (same `State` extractor, same
/// `state`), borrow-check the limit, then commit with a write lock.
/// Why it matters: the commonest "am I Cloned" mistake: this handler reads
/// `state.config.max_todos` for the rule and mutates `state.todos` — two
/// fields of one struct, one clone, no re-locks, no data copying. The
/// architecture stays legible.
async fn create_todo(State(state): State<AppState>, Json(input): Json<TodoIn>) -> (StatusCode, Json<TodoOut>) {
    if input.title.trim().is_empty() {
        // Module 08 wraps replies like this in a real error type; for now a
        // plain status + message tells the Mis shaped-idea story too.
        return (StatusCode::BAD_REQUEST, Json(TodoOut { id: 0, title: "title required".into() }));
    }

    let mut todos = state.todos.write().await;

    // The course keeps the limit as its trim: 422-style overload refusal.
    let next_id = todos.keys().max().copied().unwrap_or(0) + 1;
    if next_id > state.config.max_todos {
        return (StatusCode::INSUFFICIENT_STORAGE, Json(TodoOut { id: next_id, title: format!("the course limit is {} todos", state.config.max_todos) }));
    }

    todos.insert(next_id, input.title.clone());
    (StatusCode::CREATED, Json(TodoOut { id: next_id, title: input.title }))
}

/// GET /todos/{id} — one todo, typed, 404-style miss for unknown ids.
async fn read_todo(State(state): State<AppState>, Path(id): Path<u32>) -> (StatusCode, Json<TodoOut>) {
    let todos = state.todos.read().await;
    match todos.get(&id) {
        Some(title) => (StatusCode::OK, Json(TodoOut { id, title: title.clone() })),
        None => (
            StatusCode::NOT_FOUND,
            Json(TodoOut { id, title: format!("no todo {id}") }),
        ),
    }
}

/// DELETE /todos/{id} — 200 with the removed item, or 404 if it never existed.
async fn delete_todo(State(state): State<AppState>, Path(id): Path<u32>) -> (StatusCode, Json<TodoOut>) {
    let mut todos = state.todos.write().await;
    match todos.remove(&id) {
        Some(title) => (StatusCode::OK, Json(TodoOut { id, title })),
        None => (
            StatusCode::NOT_FOUND,
            Json(TodoOut { id, title: format!("no todo {id}") }),
        ),
    }
}

// ============================================================================
// LESSON 4: Sub-states with FromRef (handlers that see only their slice)
// ============================================================================

/// The FromRef plumbing: Config is borrowable FROM AppState.
///
/// What it does: implements `FromRef<AppState> for Config` — "clone the
/// `config` field out of any AppState".
/// Why it matters: this one impl is the ENTIRE sub-state framework: any
/// handler can now take `State<Config>` and only that field is read at
/// request time. axum-macros can generate it (`#[derive(FromRef)]`) — we
/// write it by hand here so the mechanics stay visible; Module 09 exercises
/// the derive version.
impl FromRef<AppState> for Config {
    fn from_ref(state: &AppState) -> Config {
        state.config.clone()
    }
}

/// GET /config — the handler that only reaches the config's fields.
///
/// What it does: reads from `State<Config>`: signature says config, nothing
/// else is visible from here.
/// Why it matters: this is the "make it compile-proof" end of the module:
/// handlers that should NOT touch the todo map CAN'T touch it because the
/// type does not carry it. It is one line of setup preventing the "used
/// state from wrong module" family of bugs.
async fn config_only(State(config): State<Config>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "app_name": config.app_name,
        "max_todos": config.max_todos,
        "note": "this handler sees Config only — FromRef did the slicing",
    }))
}

// ============================================================================
// LESSON 5: Dependency injection with Arc<dyn Trait>
// ============================================================================

/// GET /greet/{name} — ask the injected behavior, not the concrete type.
///
/// What it does: `state.greeter.greet(&name)` goes through `dyn Greeter` —
/// the CODE never names `EnglishGreeter`. main's single Arc decides which
/// version answers.
/// Why it matters: this is the test seam of the future (Module 11 mock
/// personalities, Module 15 repositories): swap main's `Arc::new(...)` for a
/// fake and every handler follows without recompiling its logic. The
/// `dyn`-bound is plain Rust: object-safety on `Greeter`.
async fn greet_with(State(state): State<AppState>, Path(name): Path<String>) -> String {
    state.greeter.greet(&name)
}

// ============================================================================
// LESSON 6: Extension — the OTHER sharing alley (and when to use which)
// ============================================================================

/// Arbitrary value shared below ONE layer call (anything Clone + Send).
#[derive(Clone)]
struct SharedLeftRight {
    who: String,
}

/// GET /extension — value that arrived as a per-router layer.
///
/// What it does: `Extension<SharedLeftRight>` reads the value that
/// `.layer(Extension(..))` injected above.
/// Why it matters: Extension is "state that does not enter `with_state`":
/// best for middleware-produced values (request id, current user) flowing
/// DOWN into handlers rather than for app config. Number one rule: with
/// State, the compiler checks your type; with Extension, missing values are
/// runtime 500s — module 11's middleware lessons lean on this intentionally.
async fn extension_value(Extension(shared): Extension<SharedLeftRight>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "who": shared.who,
        "note": "Extension delivered this; State would have compile checks, this has run-time trust",
    }))
}

// ============================================================================
// LESSON 7: More state tools
// ============================================================================

/// Time as a dependency.
///
/// What it does: one method returning epoch seconds.
/// Why it matters: code that calls `SystemTime::now()` directly cannot be
/// tested ("it works on Tuesdays"). Behind a trait, a test injects a clock
/// that never moves.
trait Clock: Send + Sync {
    fn now_epoch(&self) -> u64;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now_epoch(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

/// More greeters, for the registry demo.
struct HindiGreeter;
struct SpanishGreeter;

impl Greeter for HindiGreeter {
    fn greet(&self, name: &str) -> String {
        format!("Namaste, {name}!")
    }
}

impl Greeter for SpanishGreeter {
    fn greet(&self, name: &str) -> String {
        format!("Hola, {name}!")
    }
}

/// GET /hits — each call increments and returns the new total.
///
/// What it does: `fetch_add` on an `AtomicU64`.
/// Why it matters: no lock, no poisoning, no `.await` hazards. Use atomics
/// for plain counters/flags and a Mutex only when several fields must change
/// together. `Ordering::Relaxed` is correct here because nothing else depends
/// on the order of this counter relative to other memory.
async fn count_hit(State(state): State<AppState>) -> Json<u64> {
    Json(state.hits.fetch_add(1, Ordering::Relaxed) + 1)
}

/// GET /now — time from the injected `Clock`.
///
/// Why it matters: the handler cannot tell whether the clock is real. Take
/// the sub-state directly: `State<Arc<dyn Clock>>` works because of the
/// `FromRef` impl below.
async fn now_from_clock(State(clock): State<Arc<dyn Clock>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "epoch": clock.now_epoch() }))
}

impl FromRef<AppState> for Arc<dyn Clock> {
    fn from_ref(state: &AppState) -> Self {
        state.clock.clone()
    }
}

/// GET /journal — read the lines written so far.
async fn read_journal(State(state): State<AppState>) -> Json<Vec<String>> {
    Json(state.journal.lock().await.clone())
}

/// POST /journal — append a line while HOLDING the lock across an `.await`.
///
/// What it does: locks, pretends to call a slow service (10 ms sleep), pushes.
/// Why it matters: a `std::sync::MutexGuard` is not `Send`, so holding one
/// across `.await` fails to compile (good!). `tokio::sync::Mutex` is built
/// for exactly this — but it is slower for short critical sections, which is
/// why the plain counter in Lesson 2 uses the std one. Rule: lock briefly,
/// never across I/O if you can avoid it; if you cannot, use the tokio lock.
async fn write_journal(State(state): State<AppState>, body: String) -> (StatusCode, Json<usize>) {
    let mut journal = state.journal.lock().await;
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    journal.push(body.trim().to_string());
    (StatusCode::CREATED, Json(journal.len()))
}

/// GET /greet/{lang}/{name} — pick an implementation by key.
///
/// What it does: looks the language up in a `HashMap<&str, Arc<dyn Greeter>>`.
/// Why it matters: dependency injection is not only "one swap in main" — a
/// registry lets requests choose among implementations (payment providers,
/// storage backends, ...).
async fn greet_in_language(
    State(state): State<AppState>,
    Path((lang, name)): Path<(String, String)>,
) -> Response {
    match state.greeters.get(lang.as_str()) {
        Some(greeter) => greeter.greet(&name).into_response(),
        None => (StatusCode::NOT_FOUND, format!("no greeter for '{lang}' (try en, hi, es)\n")).into_response(),
    }
}

// ============================================================================
// LESSON 8: BUILD YOUR OWN — state-aware extractors, typed sub-routers, fakes
// ============================================================================

/// A read-only table of known users.
///
/// What it does: maps the `x-user` header value to a role.
/// Why it matters: stands in for a database/session store (Modules 14, 21).
struct UserDirectory {
    roles: HashMap<&'static str, &'static str>,
}

impl UserDirectory {
    fn demo() -> Self {
        Self { roles: HashMap::from([("asha", "admin"), ("ravi", "reader")]) }
    }
}

impl FromRef<AppState> for Arc<UserDirectory> {
    fn from_ref(state: &AppState) -> Self {
        state.users.clone()
    }
}

/// The authenticated caller, produced by an extractor that USES STATE.
///
/// What it does: reads the `x-user` header and looks it up in the directory
/// taken from the app state.
/// Why it matters: the `where Arc<UserDirectory>: FromRef<S>` bound says "any
/// app state that can hand me a directory". The extractor never names
/// `AppState`, so it works in every app — and handlers that take
/// `CurrentUser` cannot be reached by an anonymous caller.
struct CurrentUser {
    name: String,
    role: &'static str,
}

impl<S> FromRequestParts<S> for CurrentUser
where
    S: Send + Sync,
    Arc<UserDirectory>: FromRef<S>,
{
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let directory = Arc::<UserDirectory>::from_ref(state);
        let name = parts
            .headers
            .get("x-user")
            .and_then(|value| value.to_str().ok())
            .ok_or((StatusCode::UNAUTHORIZED, "send an x-user header (asha or ravi)\n"))?;
        let role = directory
            .roles
            .get(name)
            .copied()
            .ok_or((StatusCode::FORBIDDEN, "unknown user\n"))?;
        Ok(CurrentUser { name: name.to_string(), role })
    }
}

/// GET /whoami — the handler just asks for `CurrentUser`.
async fn whoami(user: CurrentUser) -> String {
    // "an admin", "a reader": pick the article from the first letter of the role.
    let article = if user.role.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    format!("{} is {} {}\n", user.name, article, user.role)
}

/// A sub-router that still needs the state: its type is `Router<AppState>`.
///
/// What it does: groups admin routes in their own function/module.
/// Why it matters: big apps split routes per feature; each function returns
/// `Router<AppState>` and the top-level `build_app` merges them, then calls
/// `.with_state` ONCE. Never call `.with_state` inside the sub-routers.
fn admin_routes() -> Router<AppState> {
    Router::new().route("/admin/summary", get(admin_summary))
}

/// GET /admin/summary — a few numbers from the shared state.
async fn admin_summary(State(state): State<AppState>, user: CurrentUser) -> Response {
    if user.role != "admin" {
        return (StatusCode::FORBIDDEN, "admins only\n").into_response();
    }
    let todos = state.todos.read().await.len();
    let hits = state.hits.load(Ordering::Relaxed);
    Json(serde_json::json!({ "todos": todos, "hits": hits, "app": state.config.app_name })).into_response()
}

#[cfg(test)]
mod tests {
    //! Tests drive the Router directly with `tower::ServiceExt::oneshot` — no
    //! socket, no port. A frozen `Clock` proves the injection works.

    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    struct FrozenClock;
    impl Clock for FrozenClock {
        fn now_epoch(&self) -> u64 {
            1_700_000_000
        }
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn frozen_clock_is_visible_to_handlers() {
        let mut state = production_state();
        state.clock = Arc::new(FrozenClock);
        let response = build_app(state)
            .oneshot(Request::get("/now").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(body_text(response).await, r#"{"epoch":1700000000}"#);
    }

    #[tokio::test]
    async fn counter_increments() {
        let app = build_app(production_state());
        let first = app
            .clone()
            .oneshot(Request::post("/counter").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(body_text(first).await, "1");
        let second = app
            .oneshot(Request::post("/counter").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(body_text(second).await, "2");
    }

    #[tokio::test]
    async fn current_user_extractor_checks_header_and_role() {
        let app = build_app(production_state());
        let anonymous = app
            .clone()
            .oneshot(Request::get("/whoami").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

        let reader = app
            .clone()
            .oneshot(Request::get("/admin/summary").header("x-user", "ravi").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(reader.status(), StatusCode::FORBIDDEN);

        let admin = app
            .oneshot(Request::get("/admin/summary").header("x-user", "asha").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
    }
}
