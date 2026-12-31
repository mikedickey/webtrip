# AGENTS.md

For general project background see [README.md](README.md). For the threading model, audio data flow, browser API constraints, and transport architecture see [docs/architecture.md](docs/architecture.md).

## Answering Questions vs. Changing Code

**A question is not a work order.** "Would it make sense to…", "is this
correct?", "I'm not sure this reviewer is right", "what would it take to…" ask
for a finding. Deliver the finding and stop. Confirming that a problem is real
is not authorization to fix it — whether it is worth a change, and what shape
that change takes, is the user's call.

Investigation is unrestricted: read anything, run `npm run test` / `npm run
check`, and write throwaway code to settle a question empirically rather than
reasoning about what the code probably does. But an experiment that touched
tracked files is reverted before the turn ends; the answer reports what the
experiment showed instead of leaving the change behind.

**Git operations require an instruction in the user's most recent message.**
`git commit`, `git push`, `gh pr create`, and `gh pr edit` are outward-facing —
they publish to a branch that other people and CI can see. Authorization does
not carry forward. "Create and push a PR" authorizes that PR, not the next
commit to it three questions later. A new finding about an already-pushed
branch is reported, not pushed.

**When work is the obvious next step, offer it in one line and wait.** End with
"want me to fix it?", not with the fix already applied.

## Release Status Policy

This project has not been released yet. Do not preserve or design for backward compatibility; prefer the simplest clean changes and avoid paying compatibility costs before first release.

## Threading Model and Portability

**"WASM is single-threaded" is false — never reason from it.** WebAssembly has had a
threads proposal for years, and this project *builds with it enabled*: see
`wasm_rustflags` in `package.json` (`-Ctarget-feature=+atomics`, `--shared-memory`,
the `__wasm_init_tls`/`__tls_*` exports). What is single-threaded is an individual
JavaScript *agent* (a page or a worker) and its event loop — not the WASM module, and
not this code. At runtime WebTrip already has three agents executing the same WASM
instance over one shared linear memory: the main thread, the AudioWorklet render
thread, and the WebTransport worker. Real concurrent access is happening today.

**WASM is also not the only target.** WebTrip is a reusable Rust library that happens
to ship a browser artifact first. Future iterations compile natively for desktop
operating systems and get wrapped in CLIs and other host applications, where OS
threads — not workers — will drive the same audio path. `crate-type = ["cdylib"]` and
the browser-only `web-sys` gating describe today's *build*, not the design contract.
(`npm run test` already runs the unit tests natively, off wasm32.)

Therefore:

- **Core logic must carry its own thread-safety guarantees.** Audio buffers, the
  jitter buffer/regulator, the protocol codec, and shared parameter state are
  concurrent data structures. Their soundness must follow from atomics and the
  `Send`/`Sync` contract, not from "only one thread runs anyway."
- **`Rc`, `RefCell`, `Cell`, `thread_local!`, and other non-atomic interior
  mutability are justified by a confinement argument, never by a file's name.** The
  only such argument we currently have is: *this value is captured by a JS event
  handler and is only ever touched from the one agent that registered it* — which is
  why the existing uses are the `web_sys` callback wiring inside `session.rs`,
  `audio/webrtc.rs`, `audio/webtransport.rs`, and `audio/signaling.rs`. That is a
  description of where the argument holds today, **not an allowlist**: those same
  modules also contain portable logic — `SessionStats` and the transport-failure mapping,
  `SignalingMessage`/`HubConnectionState`, `tick_decision`,
  `parse_ice_candidate_json` — that a native host will reuse against OS threads and a
  non-`web_sys` transport. Keep that logic free of thread-affine types, and keep the
  `Rc`/`RefCell` at the callback boundary rather than letting it leak inward. If a
  value can be reached from more than one agent or thread, it uses atomics regardless
  of which file it lives in.
- **Cross-thread pointers go through `SharedPtr` (`crates/core/src/stream/shared_ptr.rs`).** It
  carries the `Send`/`Sync` assertion once, in an audited place. Do not add a
  hand-rolled `unsafe impl Send`/`Sync` to a struct to silence the compiler — that
  asserts a guarantee the type may not have. If a type genuinely cannot be shared,
  fix the sharing, don't assert it away.
- **Do not weaken or remove synchronization on the grounds that the browser is
  single-threaded, and do not `cfg(target_arch = "wasm32")` around a correctness
  concern.** A data race that a browser happens to tolerate is still a data race on a
  native build.
- When a structure is *not* yet provably sound under concurrent access, say so
  explicitly in its docs (a `# Safety` or "Soundness" paragraph stating the gap) and
  link the tracking work, rather than leaving a silent assumption behind.

## Audio Levels

Any code that touches samples, gain, volume or meters follows
[docs/audio-levels.md](docs/audio-levels.md). Read it before changing that
code. The rules:

- **Samples are `f32`, full scale ±1.0**, in every buffer, API and anything
  stored. The only conversions are inside the wire codec (JackTrip integer PCM
  at 8/16/24 bits) and audio file readers/writers.
- **An amplitude setting (gain, volume, any level) is one `f32`
  linear multiplier.** 0.0 gives exact silence and 1.0 is bit-for-bit
  transparent. Values must be finite and ≥ 0, clamped to the control's
  maximum. Input mute is a separate atomic bool (`setInputMuted` /
  `getInputMuted`): while muted, meters still read the post-gain capture and
  the engine sends silent frames so the hub connection stays intact. Do not
  fake mute by writing 0.0 into input gain.
- **The monitor mix is a balance, not an amplitude**: one `f32` from 0.0 (all
  remote, the default) to 1.0 (all local), on an equal-power curve. People see
  a remote / local split, not dB.
- **Never use integers for amplitude.** That rules out percent, ×1000 and
  dB×100. Share the value with the audio thread as `f32` bits in an
  `AtomicU32`.
- **APIs and persisted settings carry the linear `f32`**, never dB or percent.
- **Gain and mix stages never clamp to ±1.0.** Clipping happens only where
  samples become fixed-point: the wire encoder, file writers, the device.
- **Ramp amplitude changes across one processing block.** Don't jump.
- **People see dB**: faders run −∞ … +6 dB with unity at 75% of the travel,
  and input trim is ±24 dB plus a mute button.
- **Meters publish linear sample peak.** The UI draws dBFS from −60 to +6 with
  peak hold and a latching clip light.
- **Convert with the shared helpers** in `crates/core/src/audio/level.rs`
  (`db_to_amplitude` / `amplitude_to_db`, exported to JS as `dbToAmplitude` /
  `amplitudeToDb`, with the range constants). Don't write another copy.

## Duplication

**Reuse before you write.** Search for an existing function, type or constant first.

**Dedupe knowledge, not text.** Extract when the copies encode one decision that must change together: a wire format, level math, a constant, a validation rule, a multi-step algorithm. Tolerate duplication when the copies are small (a few lines), coincidentally similar, or sit on opposite sides of a boundary (the crate platform rule, a Rust/JS contract). A third copy is the signal to extract the other two cases. Don't extract into a helper that needs a flag or callback to cover its callers' differences.

**Tests:** share setup and fixture builders once they repeat and aren't trivial. Keep expected values and assertions inline, since they are the test.

**Existing duplication:** fix it only if it's in code you're already changing or it caused the bug. Otherwise mention it and leave it.

## Build Commands

**Always use npm scripts for building, never call wasm-pack directly** — the WASM build requires specific flags for threading support (atomics, shared memory, TLS exports).

- `npm run build` — Build the WASM module and the React website
- `npm run build:wasm` — Build only the Rust WASM module
- `npm run build:site` — Install deps and build the React website into website/dist
- `npm run clean` — Remove pkg/, target/, and website/dist/
- `npm run serve` — Serve the website + demo (HTTP :3000 or HTTPS :8443 with TLS)

**Never run `cargo check` or `cargo test` directly** — they will fail because `web_sys` types like `WebTransport` are gated behind `web_sys_unstable_apis`. Use the npm scripts which pass the required flags:

- `npm run check:core` — Native `cargo check` of `webtrip-core`, `webtrip-api` and `webtrip` with no features; enforces that they never reach `web-sys`/`js-sys`
- `npm run check` — Run `cargo check` with correct RUSTFLAGS and WASM target
- `npm run test` — Run `cargo test` with correct RUSTFLAGS (runs native, not WASM)
- `npm run publish:crates` — `cargo publish --workspace` on the wasm target with the threading flags; the release workflow runs it on tag push (see [docs/contributing/releasing.md](docs/contributing/releasing.md)). Append `-- --dry-run` to package and verify without uploading
- `npm run doc` — Build rustdoc for every crate with `-D warnings` (`doc:core` natively for core/api, `doc:web` on the wasm target for web and the `webtrip` facade); CI runs it so broken intra-doc links fail before docs.rs
- `npm run test:wasm` — Run `wasm-bindgen-test` for browser-only modules (see [docs/contributing/testing.md](docs/contributing/testing.md) for details)

**Note**: WASM tests require a properly configured browser environment. See the testing guide for requirements and troubleshooting.

## Testing Guidelines

Every test must be able to fail on a plausible bug in production logic. Before adding a test, ask: "what realistic mistake would this catch that no existing test catches?" If the answer is "someone edited a constant on purpose" or "serde/std/the browser is broken", don't write it. Coverage percentage is never a reason by itself to add a test — no zero-assertion tests, no "doesn't throw" tests.

**Do not write:**

- Tests asserting `Default`/constructor field values, derived trait output, or getter/setter round-trips with no logic in between.
- Tests that restate a constant, a one-line `matches!`, a format string, or an enum-to-string literal. (Exception: strings that form a cross-language or wire contract — e.g. transport state strings matched by JS, the 63-byte exit packet — should be pinned, with a comment saying which contract they pin.)
- Tests of another module's code from your module's test file. Packet serialization tests belong in `protocol.rs`, not in transport tests; a thin wrapper only needs a test for the logic it adds.
- Tests of mocks, fixtures, or test helpers themselves, and tests that simulate the algorithm under test inside the test body and then assert a bare load.
- Point tests on a code path that an existing matrix/boundary/sequence test already exercises. Prefer one thorough test (full permutation matrix, both sides of each boundary, a multi-step sequence) over several single-value tests; when adding a case, extend the existing test.
- Bare atomic store/load tests, and "cross-thread" tests whose synchronization (e.g. `thread::join`) makes them unable to fail.

**Do write:**

- Wire-format pins: explicit serde renames (`priceID`, `type`, `_meta`), `flatten` shapes, `serde_repr` integer values, absolute byte layouts. A round-trip alone is not enough — serialize and deserialize can share a symmetric bug; assert the actual bytes/JSON. Conversely, a model test whose only content is re-verifying `rename_all = "camelCase"` adds nothing after the first one.
- Distinct branches and edges: validation boundaries (both sides), error paths, wraparound (`u16` sequence numbers, ring indices), empty-input early returns, null-pointer guards.
- Regression tests for fixed bugs, with a comment referencing the bug/commit.
- Browser (wasm) tests that drive real handlers with synthetic events and assert observable contracts (callback payloads, teardown ordering, promise rejection) — not browser-provided initial states or `web_sys` echoes.
- Exactly one trivial canary test per `tests/*.rs` wasm binary — a binary whose tests all fail to register is silently skipped (see [docs/contributing/testing.md](docs/contributing/testing.md)).

When deleting or refactoring production code, delete its tests rather than porting low-value ones forward.

## Architecture

### Workspace layout

A Cargo workspace of four crates. The **platform rule** is compiler-enforced:
`webtrip-core`, `webtrip-api` and the `webtrip` facade never depend on `web-sys`/`js-sys`; only
`webtrip-web` does. `npm run check:core` (run in CI) builds the portable crates
natively with no features and fails if either reaches the browser. JS exports on
portable types are `#[cfg_attr(feature = "wasm", wasm_bindgen)]` — `webtrip-web`
enables that feature. Items `webtrip-web` needs from core that are not public API are
`pub` + `#[doc(hidden)]`. Within a crate, `network` never imports `audio` and `audio`
never imports `network` (both may use `stream`); `session.rs` composes them.

- **`crates/webtrip/`** — package `webtrip`: the facade; re-exports only (`webtrip::core`, `webtrip::api`, and `webtrip::web` behind the off-by-default `web` feature)
- **`crates/core/`** — package `webtrip-core`; portable: `audio/`, `network/` (protocol, transport trait), `stream/` (shared_ptr, ring_buffer, regulator), `lifecycle.rs`, `session_stats.rs`
- **`crates/api/`** — package `webtrip-api`; portable: `api/` (reqwest client) and `models/`
- **`crates/web/`** — package `webtrip-web`, the cdylib built as `pkg/webtrip.js` (`--out-name webtrip`); browser hosts: `audio/` (devices, engine, worklet), `network/` (webrtc, webtransport, signaling), `session.rs`, `connection.rs`, `tick_clock.rs`, `lib.rs`

### Key Modules

- **`crates/web/src/session.rs`** — `WebTripSession`: top-level orchestrator; audio (`startAudio`/`stopAudio`) and network (`connectNetwork`/`disconnectNetwork`) are independent, `connect`/`disconnect` do both; owns the audio engine and its connections; each connection owns its transport and its own `Regulator` + `RingBuffer`, retired (never reset) when it ends
- **`crates/core/src/lifecycle.rs`** — Portable connect/disconnect (`Lifecycle`) and audio start/stop (`AudioLifecycle`) state machines (each one atomic epoch+state word) that `WebTripSession` consults before acquiring, publishing, or releasing resources
- **`crates/web/src/tick_clock.rs`** — `TickClock`: ticks a published WebRTC transport from the audio callback while audio runs, on an interval otherwise
- **`crates/core/src/stream/regulator.rs`** — Jitter buffer with Burg PLC (packet loss concealment), ported from JackTrip C++
- **`crates/core/src/network/protocol.rs`** — JackTrip 16-byte wire protocol (serialization, sample rate encoding)
- **`crates/web/src/network/signaling.rs`** — Hub server WebSocket signaling for WebRTC/WebTransport
- **`crates/core/src/stream/ring_buffer.rs`** — Lock-free SPSC queue with `Atomics.waitAsync` wake-up
- **`crates/core/src/audio/params.rs`** — Atomic shared state for gain, volume and meters across threads (units and rules: [docs/audio-levels.md](docs/audio-levels.md))
- **`crates/api/src/api/`** — HTTP API client (reqwest) for JackTrip Virtual Studio REST API
- **`crates/api/src/models/`** — Typed data models with auto-generated TypeScript types via `tsify-next`
- **`crates/web/src/lib.rs`** — WASM entry point, exports `init()` and public types to JavaScript
- **`website/`** — React SPA for webtrip.dev (Vite, own package.json); the demo lives at the `/demo` route (`website/src/pages/demo/`) and loads the wasm-pack output at runtime from `/pkg/` (unbundled; the AudioWorklet and WebTransport worker re-import the glue by its own `import.meta.url` via `dependent_module!`, so it must stay a module with its real export names — published to npm as `webtrip`, where consumers get the same via dynamic `import()`). `website/server.js` serves the built site plus repo-root `pkg/` with the COOP/COEP headers SharedArrayBuffer needs
- **`docs/`** — the public guide (top-level `docs/*.md`, rendered on webtrip.dev under `/docs/<slug>` by `website/src/pages/docs/`; add a new page to the `ORDER` list in `content.ts`). `docs/contributing/` is GitHub-only. API reference is rustdoc, published to docs.rs; each crate's `README.md` is its crate-level doc (`#![doc = include_str!("../README.md")]`), so README code blocks are doctests
- **`plans/`** — planning documents for work that is in progress, already completed, or superseded; see [plans/AGENTS.md](plans/AGENTS.md). Only read files in this directory when actively working on a specific plan, or when trying to understand the original implementation of a specific feature — do not read it otherwise

## Rust/WASM Specifics

- **Nightly toolchain** required (see `rust-toolchain.toml`) — needed for the unstable cargo flags `-Zbuild-std` (rebuild `std` with atomics/bulk-memory so it can link against shared memory) and `-Zno-profiler-runtime` (wasm coverage builds). The crate itself is stable Rust; no `#![feature(...)]` anywhere. See [Toolchain Requirements](docs/contributing/toolchain.md) for what would have to change to drop nightly.
- **Target**: `wasm32-unknown-unknown`
- **Crate type**: `cdylib` — the current build produces a WASM binary rather than an
  rlib. This is a property of today's artifact, not a design constraint; write the
  code as a portable, thread-safe library (see [Threading Model and
  Portability](#threading-model-and-portability))
- JS interop via `wasm-bindgen`; browser APIs via `web-sys` (feature-gated, see Cargo.toml)
- The hub server may create its own WebRTC data channel — both client and server-created channels need message handlers

## API Integration

- JackTrip API base: `https://test.jacktrip.com/api`
- OpenAPI spec: `https://test.jacktrip.com/api/redirect/openapi`
- API client reference lives in rustdoc on `crates/api/src/api/` (published to docs.rs); architecture docs in `docs/architecture.md`

## Environment-specific instructions

Only read the doc for your environment; skip the others.

| Environment | Instructions |
|-------------|--------------|
| Cursor Cloud | Read [docs/contributing/cursor-cloud.md](docs/contributing/cursor-cloud.md) before running tests or opening the app in Chrome |
