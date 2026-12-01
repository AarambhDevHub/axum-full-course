# Module 07 - Shared State

## What You'll Learn

- `State<T>` + `.with_state(...)` — the framework owns your `AppState`
- `Arc<Mutex<T>>` (std lock, microsecond sections) vs `Arc<RwLock<T>>` (tokio
  lock, safely held across `.await`)
- Sub-states with `FromRef` — handlers that see only their slice
- Dependency injection with `Arc<dyn Trait>`
- `Extension<T>` vs `State<T>` — two sharing alleys, different safety story
- Lock-free counters with `AtomicU64` (before you reach for a `Mutex`)
- Time as an injected dependency (`Arc<dyn Clock>`) and a registry of trait objects
- `tokio::sync::Mutex` held across an `.await`
- **Build your own:** a state-aware extractor (`CurrentUser` built on `FromRef`), typed
  sub-routers (`Router<AppState>`), and swapping in a fake state for tests

## Prerequisites

- Module 02 Lesson 3 (Arc/Mutex), Module 05 (extractors)

## How to Run

```bash
cargo run -p module-07-state
```

This module listens on **http://127.0.0.1:3007** (set `AXUM_PORT` to change it).

Run the tests (no server needed):

```bash
cargo test -p module-07-state
```

## Endpoints

| Method | Path | Status | Purpose |
|--------|------|--------|---------|
| GET | `/` | 200 | JSON dashboard |
| GET | `/counter` | 200 | `State<AppState>` + std `Mutex` read |
| POST | `/counter` | 200 | Increment under the same lock |
| GET | `/todos` | 200 | `tokio::sync::RwLock` read-lock list |
| POST | `/todos` | 201 / 400 / 507 | Create if under `config.max_todos` |
| GET | `/todos/{id}` | 200 / 404 | One todo |
| DELETE | `/todos/{id}` | 200 / 404 | Remove one |
| GET | `/config` | 200 | `State<Config>` — sub-state via `FromRef` |
| GET | `/greet/{name}` | 200 | `Arc<dyn Greeter>` dependency injection |
| GET | `/extension` | 200 | `Extension<T>` (the layer-delivered alternative) |
| GET | `/hits` | 200 | `AtomicU64::fetch_add` — no lock at all |
| GET | `/now` | 200 | `State<Arc<dyn Clock>>` (sub-state via `FromRef`) |
| GET, POST | `/journal` | 200 / 201 | `tokio::sync::Mutex` guard held across `.await` |
| GET | `/greet/{lang}/{name}` | 200 / 404 | Registry `HashMap<&str, Arc<dyn Greeter>>` (`en`, `hi`, `es`) |
| GET | `/whoami` | 200 / 401 / 403 | **Custom extractor** `CurrentUser` (`x-user: asha` or `ravi`) |
| GET | `/admin/summary` | 200 / 403 | Sub-router typed `Router<AppState>`; admins only |

## Key Concepts

```rust
#[derive(Clone)]
struct AppState {
    counter: Arc<std::sync::Mutex<u64>>,          // std: short, no awaits inside
    todos:   Arc<tokio::sync::RwLock<HashMap<u32, String>>>, // tokio: await-safe
    config:  Config,
    greeter: Arc<dyn Greeter>,                    // injected behavior
}

Router::new()
    .route("/counter", get(read).post(increment))
    .with_state(app_state)   // once, at the end — all handlers check out
```

- `State` hands handlers a cheap `Clone` of the state (it's `Arc`s inside).
- `FromRef`: one `impl FromRef<AppState> for Config` makes `State<Config>`
  legal everywhere next to `State<AppState>` — smaller signatures, compiler-
  guaranteed boundaries.
- **Which lock?** one integer → `AtomicU64`; short critical section, no `.await` inside →
  `std::sync::Mutex`; must hold across `.await` → `tokio::sync::Mutex`/`RwLock`.
- **Build a state-aware extractor** by bounding on `FromRef` instead of naming `AppState`:

  ```rust
  impl<S> FromRequestParts<S> for CurrentUser
  where S: Send + Sync, Arc<UserDirectory>: FromRef<S>
  {
      type Rejection = (StatusCode, &'static str);
      async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
          let directory = Arc::<UserDirectory>::from_ref(state);
          /* read x-user, look it up, or reject */
      }
  }
  ```

- **Sub-routers** are `Router<AppState>`; merge them, then call `.with_state(..)` **once** at the end.
  `build_app(state) -> Router` makes the whole app testable with `tower::ServiceExt::oneshot`.
- `Extension` works without compile checks (values may be missing at
  runtime); `State` is checked by the Router construction.

## Working Examples

- OneAppState — `struct AppState` with two lock flavors
- CounterShare — `/counter` GET+POST
- TodoStore — `/todos` + `/todos/{id}` (tokio RwLock across awaits)
- SubState — `/config` via `FromRef`
- InjectedTrait — `/greet/{name}`
- ExtensionAlley — `/extension`
- AtomicsAndClock — `/hits`, `/now`
- AsyncLock — `/journal`
- TraitRegistry — `/greet/{lang}/{name}`
- CustomStateExtractor — `/whoami`, `/admin/summary`
- FakeStateTests — `cargo test -p module-07-state`

## Try It

```bash
BASE=http://127.0.0.1:3007

curl -s  $BASE/counter                  # 0
curl -si -X POST $BASE/counter          # 1 (run twice for 2)
curl -s  $BASE/todos                    # the seed list
curl -si -X POST -H 'content-type: application/json' \
     -d '{"title":"build module 07"}' $BASE/todos        # 201, id 3
curl -s  $BASE/todos/3                  # 200
curl -si -X DELETE $BASE/todos/3        # 200 echoes the removed item
curl -si -X POST -H 'content-type: application/json' \
     -d '{"title":"   "}' $BASE/todos   # 400: blank title
curl -s  $BASE/config                   # FromRef sub-state
curl -s  $BASE/greet/Darshan            # the injected Greeter
curl -s  $BASE/extension                # Extension value from the layer
curl -s  $BASE/hits && curl -s $BASE/hits               # 1, 2 (atomic)
curl -s  $BASE/now                                      # epoch from the injected clock
curl -si -X POST -d 'first entry' $BASE/journal         # 201, tokio Mutex across await
curl -s  $BASE/journal
curl -s  $BASE/greet/hi/Darshan && curl -s $BASE/greet/es/Darshan
curl -si $BASE/greet/xx/Darshan                         # 404 unknown language
curl -si $BASE/whoami                                   # 401 no header
curl -s  -H 'x-user: asha' $BASE/whoami                 # asha is an admin
curl -si -H 'x-user: ravi' $BASE/admin/summary          # 403
curl -s  -H 'x-user: asha' $BASE/admin/summary          # numbers from shared state
# press the limit (max_todos = 5), then:
curl -si -X POST -H 'content-type: application/json' \
     -d '{"title":"one too many"}' $BASE/todos   # 507
```

## Common Mistakes

- Holding a std `Mutex` guard ACROSS an `.await` — blocks the runtime and,
  with `MutexGuard` non-Send, fails to compile inside async handlers; use
  the tokio `RwLock` for anything await-shaped.
- Forgetting `.with_state(...)` (or attaching after `serve`) — Router
  construction won't type-check.
- Making `AppState` not `Clone` — the derive on the wrapper + `Arc` fields
  is the deal; cloning clones pointers, not your maps.
- Reaching `state.greeter` without `+ Send + Sync` in the trait bound —
  handlers must be Sync (the 0.8 rule), so shared values are too.
- Passing state around by hand ("stores as function parameters") — from this
  module on, `State` is the only approved vehicle for handler-visible data.

- Calling `.with_state(..)` inside a sub-router and then merging — build sub-routers as
  `Router<AppState>` and finalise once at the top.
- Naming `AppState` inside a reusable extractor — bound on `FromRef` so it works with any app.
- Using `Ordering::SeqCst` everywhere "to be safe" — `Relaxed` is right for an isolated counter.

## Exercises

1. Add `GET /counter/reset` that zeroes the counter but refuses unless the
   body is exactly `{"confirm": true}` (Module 05's Json).
2. Split `AppState` into `DbState`/`AuthState` sub-states with `FromRef`
   each, and make `/todos` take only the sub-state it needs.
3. Add a second `Greeter` impl (`HindiGreeter`) and an env var (Module 01's
   trick) to pick which one main installs.
4. Move `Extension` below the `/extension` route registration in the chain —
   request it, watch it 500, and explain why (layer covers routes added
   before it, not after).
5. Add a `FixedClock` to the test module and assert `/now` returns its value (already done once — add a second route).
6. Build a `RequireAdmin` extractor that wraps `CurrentUser` and rejects non-admins, then use it on `/admin/summary`.
7. Convert the todos limit response into Module 03-style tuple
   `(StatusCode::INSUFFICIENT_STORAGE, Json<Value>)` with a problem-style body.

Previous: [Module 06](../module-06-responses)

Next: Module 08 - Error Handling (coming soon — published with its video)
