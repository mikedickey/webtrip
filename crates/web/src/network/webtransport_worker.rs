//! WebTransport Worker Module
//!
//! This module provides the worker-side implementation for WebTransport audio transport.
//! It runs in a dedicated Web Worker thread, handling all network I/O independently
//! from the main thread and AudioWorklet.
//!
//! ## Architecture
//!
//! ```text
//! Main Thread                    Worker Thread (this module)
//! ┌────────────┐                 ┌─────────────────────────┐
//! │  Session   │ ───postMessage──>│  WebTransportWorker     │
//! │            │                 │    ├─ send_loop()       │
//! │            │                 │    └─ receive_loop()    │
//! └────────────┘                 └─────────────────────────┘
//!       │                                    │
//!       │  SharedArrayBuffer                 │
//!       ▼                                    ▼
//! ┌─────────────────────────────────────────────────────────┐
//! │           RingBuffer          │        Regulator        │
//! │     (AudioWorklet writes)     │   (AudioWorklet reads)  │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Thread Safety
//!
//! - RingBuffer and Regulator use atomics for lock-free access
//! - Worker accesses these via raw pointers (valid because WASM memory is SharedArrayBuffer)
//! - No locks are needed - atomics provide the necessary synchronization

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use js_sys::{Object, Reflect, Uint8Array};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use webtrip_core::stream::ring_buffer::RingBuffer;
use webtrip_core::stream::regulator::Regulator;
use webtrip_core::stream::shared_ptr::SharedPtr;
use webtrip_core::network::protocol::{AudioPacket, make_exit_packet, packet_bytes, DEFAULT_BIT_DEPTH};
use webtrip_core::limits::{MAX_FPP, MAX_WIRE_CHANNELS};
use webtrip_core::network::transport::fit_send_fpp;
#[cfg(target_arch = "wasm32")]
use webtrip_core::network::transport::HIGH_RATE_WARN_INTERVAL;
use webtrip_core::network::transport::deliver_received_packet;

/// Datagrams the browser may queue for the receive loop before it drops new
/// arrivals (`WebTransportDatagramDuplexStream.incomingMaxBufferedDatagrams`,
/// formerly `incomingHighWaterMark`; see [`set_incoming_datagram_queue`]).
///
/// The receive loop takes one datagram per awaited `read()`, sharing the
/// worker's event loop with the send loop, so datagrams that land while it is
/// busy wait in the browser's queue. Left at the browser's small default, that
/// queue overflowed often enough to lose ~18% of a 375 packet/s stream: the
/// server's QUIC stack saw every datagram acknowledged, but each lost one left a
/// single-packet gap at the regulator. 64 packets is ~170 ms at 128 frames/48 kHz:
/// it absorbs a stalled worker without adding latency, since the queue is
/// drained as fast as datagrams arrive.
const INCOMING_DATAGRAM_HIGH_WATER_MARK: f64 = 64.0;

/// Raise the browser's incoming datagram queue to [`INCOMING_DATAGRAM_HIGH_WATER_MARK`].
///
/// The spec renamed `incomingHighWaterMark` to `incomingMaxBufferedDatagrams`.
/// Firefox 160 removed the old name (assigning it is a silent no-op there) while
/// Chromium still ships only the old one, so set whichever the browser exposes.
/// `web-sys` binds only the old name, hence the reflective access.
fn set_incoming_datagram_queue(datagrams: &web_sys::WebTransportDatagramDuplexStream) {
    let target: &JsValue = datagrams.as_ref();
    let name = if Reflect::has(target, &"incomingMaxBufferedDatagrams".into()).unwrap_or(false) {
        "incomingMaxBufferedDatagrams"
    } else {
        "incomingHighWaterMark"
    };
    if let Err(e) = Reflect::set(target, &name.into(), &INCOMING_DATAGRAM_HIGH_WATER_MARK.into()) {
        web_sys::console::warn_1(&format!("[WebTransport Worker] could not set {name}: {e:?}").into());
    }
}

/// Open the writer for outgoing datagrams.
///
/// The spec replaced the `datagrams.writable` attribute with
/// `datagrams.createWritable()`. Safari ships only the method, and some
/// browsers only the attribute, so use whichever is there. `web-sys` binds only
/// the attribute, hence the reflective access.
fn datagram_writer(
    datagrams: &web_sys::WebTransportDatagramDuplexStream,
) -> Result<web_sys::WritableStreamDefaultWriter, JsValue> {
    let create = Reflect::get(datagrams.as_ref(), &"createWritable".into())?;
    let writable: web_sys::WritableStream = match create.dyn_ref::<js_sys::Function>() {
        Some(create) => create.call0(datagrams.as_ref())?.unchecked_into(),
        None => datagrams.writable(),
    };
    writable.get_writer()
}

/// Number of interleaved samples in one outgoing audio packet for the given
/// buffer size (samples per channel) and channel count.
///
/// This is the threshold the send loop compares the ring buffer's fill level
/// against. Extracted as a pure function so the framing math is the single
/// source of truth and testable natively.
fn samples_per_packet(buffer_size: usize, channels: u8) -> u32 {
    (buffer_size * channels as usize) as u32
}

/// Whether the send loop should assemble and send a packet now, or sleep until
/// more audio is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendDecision {
    /// The ring buffer holds at least a full packet's worth of samples.
    Process,
    /// Not enough samples buffered yet — wait for the AudioWorklet to produce more.
    Wait,
}

/// Decide whether the send loop should process or wait.
///
/// Processes as soon as the ring buffer holds at least one full packet
/// (`available >= needed`), otherwise waits. Extracted so the "process vs wait"
/// decision can be tested without a ring buffer or transport.
fn send_decision(available_samples: u32, samples_needed: u32) -> SendDecision {
    if available_samples >= samples_needed {
        SendDecision::Process
    } else {
        SendDecision::Wait
    }
}

/// How a deserialize error should be surfaced, based on the running error
/// accounting.
///
/// Single corrupted datagrams are expected under real network conditions, so
/// they are logged individually ([`ReceiveErrorLevel::Isolated`]). A sustained
/// high failure rate is a sign the connection may be degraded and warrants a
/// throttled, louder warning ([`ReceiveErrorLevel::HighRate`]). Extracted as a
/// pure function (mirroring [`send_decision`]) so the threshold is the single
/// source of truth and testable natively without a browser or transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceiveErrorLevel {
    /// An isolated deserialize failure — log once, keep going.
    Isolated,
    /// Errors dominate the received packets (>10 errors and >50% rate).
    HighRate,
}

/// Classify a deserialize error against the cumulative receive counters.
///
/// Returns [`ReceiveErrorLevel::HighRate`] once more than 10 errors have
/// occurred *and* they account for more than half of all received packets;
/// otherwise [`ReceiveErrorLevel::Isolated`].
fn classify_receive_error(receive_errors: u64, packets_received: u64) -> ReceiveErrorLevel {
    if receive_errors > 10 && packets_received > 0 {
        let error_rate = receive_errors as f64 / packets_received as f64;
        if error_rate > 0.5 {
            return ReceiveErrorLevel::HighRate;
        }
    }
    ReceiveErrorLevel::Isolated
}

/// Process one received datagram: account for it in `stats`, then (when a
/// `regulator` is present) deserialize and deliver it (the network → jitter
/// buffer feed that triggers PLC) or record the deserialize error.
///
/// The packet/byte counters are bumped unconditionally so worker stats stay
/// accurate even during an init/teardown race where the regulator pointer is
/// not yet wired (`regulator == None`); there is simply nowhere to deliver the
/// audio in that window, so deserialization is skipped.
///
/// This is the per-datagram body of [`receive_loop`], lifted out so the
/// realtime-correctness logic (deserialize → deliver, error accounting,
/// high-error-rate classification) is unit-testable without a live
/// WebTransport connection. The `unsafe` raw-pointer deref of the regulator
/// stays at the [`receive_loop`] call site; here it is an ordinary `&`.
/// Deserialize-and-push itself lives in
/// [`deliver_received_packet`](webtrip_core::network::transport::deliver_received_packet),
/// shared with the WebRTC transport's receive path; a rejected push outcome is
/// already warned on there, so only the deserialize `Err` case needs handling
/// here.
fn handle_datagram(
    data: &[u8],
    regulator: Option<&Regulator>,
    samples: &mut Vec<f32>,
    stats: &mut WebTransportWorkerStats,
    now_ms: f64,
) {
    stats.packets_received += 1;
    stats.bytes_received += data.len() as u64;

    let Some(regulator) = regulator else {
        return;
    };

    match deliver_received_packet(regulator, data, samples, now_ms) {
        Ok(_outcome) => {}
        Err(_e) => {
            stats.receive_errors += 1;

            // Log but continue — single corrupted packets are expected under
            // real network conditions. A sustained high rate gets a louder
            // warning, but only once per `HIGH_RATE_WARN_INTERVAL` errors:
            // otherwise a degraded link would have the realtime receive loop
            // spam `console.warn` on every bad datagram. The console logging is
            // browser-only.
            #[cfg(target_arch = "wasm32")]
            match classify_receive_error(stats.receive_errors, stats.packets_received) {
                ReceiveErrorLevel::HighRate => {
                    if stats.receive_errors % HIGH_RATE_WARN_INTERVAL == 0 {
                        let error_rate =
                            stats.receive_errors as f64 / stats.packets_received as f64;
                        web_sys::console::warn_1(&format!(
                            "[WebTransport Worker] ⚠️ High error rate ({:.1}%), deserialization error: {:?}",
                            error_rate * 100.0, _e
                        ).into());
                    }
                }
                ReceiveErrorLevel::Isolated => {
                    web_sys::console::warn_1(&format!(
                        "[WebTransport Worker] ⚠️ Deserialize error: {:?}",
                        _e
                    ).into());
                }
            }
        }
    }
}

/// Post a message to the main thread from the worker
fn post_message_to_main(msg: &JsValue) {
    // Get the global worker scope
    let global = js_sys::global().unchecked_into::<web_sys::DedicatedWorkerGlobalScope>();
    let _ = global.post_message(msg);
}

fn post_error_to_main(msg: &str) {
    let obj = Object::new();
    let _ = Reflect::set(&obj, &"type".into(), &"error".into());
    let _ = Reflect::set(&obj, &"error".into(), &msg.into());
    post_message_to_main(&obj.into());
}

/// Stop the worker and notify the main thread that the connection failed.
///
/// Shared by the send and receive loops' fatal-error branches so the
/// "flip `running` off + post an error to main" teardown lives in one place
/// rather than being duplicated per loop.
fn signal_connection_failed(reason: &str) {
    WORKER_STATE.with(|state| state.borrow().stop());
    // Cancel any pending datagram read so the receive loop exits promptly.
    cancel_datagram_reader();
    post_error_to_main(reason);
}

/// Whether the worker may post `"disconnected"` to the main thread.
///
/// The ack is the synchronization point the session awaits before
/// freeing the connection's buffers: both the send loop (after flushing exit packets) and
/// the receive loop must have exited. Posting earlier would let a still-running
/// receive task push into the regulator after the main thread proceeds.
fn should_post_disconnected(
    pending_disconnect_ack: bool,
    send_loop_exited: bool,
    receive_loop_exited: bool,
) -> bool {
    pending_disconnect_ack && send_loop_exited && receive_loop_exited
}

/// After `reader.read()` resolves with datagram bytes, deliver them only when
/// the worker is still running.
///
/// The receive loop checks [`WorkerState::is_running`] *before* awaiting the
/// read. A `worker_disconnect()` that lands while that read is pending would
/// otherwise still push. Callers re-check `running` after the read settles and
/// pass the result here; when it is `false` this returns without calling
/// [`handle_datagram`].
///
/// Returns `true` when the receive loop should keep reading, `false` when it
/// should exit (disconnect observed after the read).
fn deliver_datagram_if_running(
    running: bool,
    data: &[u8],
    regulator: Option<&Regulator>,
    samples: &mut Vec<f32>,
    stats: &mut WebTransportWorkerStats,
    now_ms: f64,
) -> bool {
    if !running {
        return false;
    }
    handle_datagram(data, regulator, samples, stats, now_ms);
    true
}

/// Cancel the datagram reader's pending `read()`, if any.
///
/// Fire-and-forget: the pending `JsFuture` in [`receive_loop`] settles as an
/// error (or done), and that loop's post-read `running` check / Err branch
/// exits without pushing. Uses `Reflect` so we do not depend on a web-sys
/// mixin feature for `cancel()`.
fn cancel_datagram_reader() {
    WORKER_STATE.with(|state| {
        let state = state.borrow();
        let reader = state.datagram_reader.borrow();
        let Some(reader) = reader.as_ref() else {
            return;
        };
        if let Ok(cancel) = Reflect::get(reader.as_ref(), &"cancel".into()) {
            if let Ok(cancel_fn) = cancel.dyn_into::<js_sys::Function>() {
                let _ = cancel_fn.call0(reader.as_ref());
            }
        }
    });
}

/// Record that the send loop has finished. When `want_disconnect_ack` is set
/// (graceful `worker_disconnect` path after exit packets), arm the pending
/// ack and post `"disconnected"` once the receive loop has also exited.
fn mark_send_loop_exited(want_disconnect_ack: bool) {
    WORKER_STATE.with(|state| {
        let state = state.borrow();
        if want_disconnect_ack {
            state
                .pending_disconnect_ack
                .store(true, Ordering::SeqCst);
        }
        state.send_loop_exited.store(true, Ordering::SeqCst);
    });
    maybe_post_disconnected();
}

/// Record that the receive loop has finished, then try to post the graceful
/// disconnect ack if the send loop already armed it.
fn mark_receive_loop_exited() {
    WORKER_STATE.with(|state| {
        state
            .borrow()
            .receive_loop_exited
            .store(true, Ordering::SeqCst);
        // Drop the reader handle so a later connect cannot cancel a stale one.
        *state.borrow().datagram_reader.borrow_mut() = None;
    });
    maybe_post_disconnected();
}

/// Post `"disconnected"` exactly once when both loops have exited and a
/// graceful ack is pending.
fn maybe_post_disconnected() {
    let should_post = WORKER_STATE.with(|state| {
        let state = state.borrow();
        let pending = state.pending_disconnect_ack.load(Ordering::SeqCst);
        let send_done = state.send_loop_exited.load(Ordering::SeqCst);
        let recv_done = state.receive_loop_exited.load(Ordering::SeqCst);
        if should_post_disconnected(pending, send_done, recv_done) {
            // Clear pending first so a cooperative re-entry cannot double-post.
            state
                .pending_disconnect_ack
                .store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    });
    if should_post {
        post_message_to_main(&JsValue::from_str("disconnected"));
    }
}

/// Worker state shared between message handler and transport loops
struct WorkerState {
    /// Shared pointer to RingBuffer (send path: AudioWorklet -> Network); `&self` API.
    ring_buffer_ptr: SharedPtr<RingBuffer>,
    /// Shared pointer to Regulator (receive path: Network -> AudioWorklet); `&self` SPSC API.
    regulator_ptr: SharedPtr<Regulator>,
    /// Audio buffer configuration
    buffer_size: usize,
    /// Payload width of every outbound packet (and the ring buffer's width)
    send_channels: u8,
    /// Channel count asked back from the peer in every outbound header
    receive_channels: u8,
    /// Sequence number for outgoing packets
    sequence_number: AtomicU16,
    /// Timestamp for outgoing packets
    timestamp: AtomicU64,
    /// Flag to signal loops to stop
    running: AtomicBool,
    /// Set when [`send_loop`] has returned (after any graceful exit-packet flush).
    send_loop_exited: AtomicBool,
    /// Set when [`receive_loop`] has returned.
    receive_loop_exited: AtomicBool,
    /// Armed by the send loop on graceful disconnect; [`maybe_post_disconnected`]
    /// posts `"disconnected"` once both loops have exited.
    pending_disconnect_ack: AtomicBool,
    /// Reusable buffers for packet processing (avoid allocations in hot path)
    audio_buffer: RefCell<Vec<f32>>,
    packet_buffer: RefCell<Vec<u8>>,
    samples_buffer: RefCell<Vec<f32>>,
    /// Cached Int32Array for Atomics.wait() operations.
    /// Only touched on the single worker thread that owns this state
    /// (lives in the `WORKER_STATE` thread-local below).
    has_data_int32_array: RefCell<Option<js_sys::Int32Array>>,
    /// Datagram stream reader held so [`worker_disconnect`] / connection-lost
    /// can `cancel()` a pending `read()` and unblock [`receive_loop`].
    /// Confined to the worker agent that registered it.
    datagram_reader: RefCell<Option<web_sys::ReadableStreamDefaultReader>>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            ring_buffer_ptr: SharedPtr::null(),
            regulator_ptr: SharedPtr::null(),
            buffer_size: 128,
            send_channels: 1,
            receive_channels: 2,
            sequence_number: AtomicU16::new(0),
            timestamp: AtomicU64::new(0),
            running: AtomicBool::new(false),
            send_loop_exited: AtomicBool::new(true),
            receive_loop_exited: AtomicBool::new(true),
            pending_disconnect_ack: AtomicBool::new(false),
            audio_buffer: RefCell::new(Vec::new()),
            packet_buffer: RefCell::new(Vec::new()),
            samples_buffer: RefCell::new(Vec::new()),
            has_data_int32_array: RefCell::new(None),
            datagram_reader: RefCell::new(None),
        }
    }

    /// Point the worker at a connection's buffers and record its wire format.
    ///
    /// # Safety
    ///
    /// `ring_ptr` and `reg_ptr` must each be 0 (null) or the address of a live
    /// `RingBuffer` / `Regulator` that stays alive until this worker has been
    /// terminated (so its send and receive loops have exited). The main-thread
    /// session publishes the addresses of the connection's boxed buffers and
    /// keeps them alive, live then retired, for exactly that long.
    unsafe fn configure(
        &mut self,
        ring_ptr: usize,
        reg_ptr: usize,
        buffer_size: usize,
        send_channels: u8,
        receive_channels: u8,
    ) {
        // SAFETY: the caller's contract (see `# Safety`) is that each address is
        // null or a live buffer that outlives this worker.
        unsafe {
            self.ring_buffer_ptr = SharedPtr::from_addr(ring_ptr);
            self.regulator_ptr = SharedPtr::from_addr(reg_ptr);
        }
        self.send_channels = send_channels;
        self.receive_channels = receive_channels;
        self.set_send_fpp(buffer_size);
        // Receive scratch is sized by the widest packet the wire allows
        // (`MAX_FPP` frames of `MAX_WIRE_CHANNELS`). The peer's payload width
        // (`num_outgoing_channels`) is independent of the `receive_channels`
        // we requested, and the regulator adopts it up to that same limit, so
        // sizing by our request would regrow the Vec on the first wider packet.
        // Independent of the send fpp, so a send-fpp change never touches it.
        *self.samples_buffer.borrow_mut() =
            Vec::with_capacity(MAX_FPP * MAX_WIRE_CHANNELS as usize);

        // Set up Int32Array for Atomics.wait() on the ring buffer's has_data flag
        if let Some(ring_buffer) = self.ring_buffer_ptr.as_ref() {
            let flag_ptr = ring_buffer.get_has_data_flag_ptr();

            // Create Int32Array view of the has_data flag
            // Safety: The flag is an AtomicU32 at a valid memory location in SharedArrayBuffer
            let int32_array = unsafe {
                js_sys::Int32Array::view_mut_raw(flag_ptr as *mut i32, 1)
            };

            *self.has_data_int32_array.borrow_mut() = Some(int32_array);
        } else {
            // No ring buffer: drop any cached view so it always tracks the
            // current ring buffer. Otherwise a re-`configure()` with a null
            // pointer would leave a stale `Int32Array` pointing at a buffer
            // that's no longer valid, which `worker_disconnect()` would then
            // `Atomics.notify` on.
            *self.has_data_int32_array.borrow_mut() = None;
        }
    }

    /// Change the frames per outbound packet and resize the scratch buffers
    /// that depend on it — only those. Deliberately not a re-`configure()`,
    /// which would also re-derive the ring-buffer view. Called before the
    /// send loop starts: once at `configure` with the preferred fpp, and again
    /// once connected if the session's datagram limit requires fewer frames.
    fn set_send_fpp(&mut self, fpp: usize) {
        self.buffer_size = fpp;
        let samples_per_packet = samples_per_packet(fpp, self.send_channels) as usize;
        *self.audio_buffer.borrow_mut() = vec![0.0f32; samples_per_packet];

        let max_packet_size = packet_bytes(fpp, self.send_channels, DEFAULT_BIT_DEPTH);
        *self.packet_buffer.borrow_mut() = vec![0u8; max_packet_size];
    }

    fn start(&self) {
        self.running.store(true, Ordering::SeqCst);
        // Loops are about to be spawned; clear prior-exit / ack state.
        self.send_loop_exited.store(false, Ordering::SeqCst);
        self.receive_loop_exited.store(false, Ordering::SeqCst);
        self.pending_disconnect_ack.store(false, Ordering::SeqCst);
        *self.datagram_reader.borrow_mut() = None;
    }

    fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Undo [`start`](Self::start) when connect fails before the loops are
    /// spawned: nothing will ever run, so mark both loops exited (the idle
    /// state `new()` begins in) rather than leave them "pending" forever.
    ///
    /// Returns `true` when [`stop`](Self::stop) already ran during the connect
    /// (a `worker_disconnect` landed while it was awaiting). That call saw the
    /// loops as live and so posted no ack; the caller owes it now.
    fn abort_start(&self) -> bool {
        let disconnect_requested = !self.running.swap(false, Ordering::SeqCst);
        self.send_loop_exited.store(true, Ordering::SeqCst);
        self.receive_loop_exited.store(true, Ordering::SeqCst);
        disconnect_requested
    }

    /// True when neither loop is live (never started, finished, or aborted).
    /// Only a loop can arm and post the disconnect ack, so with none live
    /// `worker_disconnect` must ack itself.
    fn loops_idle(&self) -> bool {
        self.send_loop_exited.load(Ordering::SeqCst)
            && self.receive_loop_exited.load(Ordering::SeqCst)
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

thread_local! {
    static WORKER_STATE: RefCell<WorkerState> = RefCell::new(WorkerState::new());
}

/// Statistics for the WebTransport worker
#[derive(Debug, Clone, Default)]
pub(crate) struct WebTransportWorkerStats {
    /// Datagrams written successfully.
    pub(crate) packets_sent: u64,
    /// Datagrams read, whether or not they decoded.
    pub(crate) packets_received: u64,
    /// Bytes in the datagrams written successfully.
    pub(crate) bytes_sent: u64,
    /// Bytes in every datagram read.
    pub(crate) bytes_received: u64,
    /// Datagram writes that failed.
    pub(crate) send_errors: u64,
    /// Received datagrams that failed to decode as audio packets.
    pub(crate) receive_errors: u64,
}

// Global stats (accessed from async loops)
thread_local! {
    static STATS: RefCell<WebTransportWorkerStats> = RefCell::new(WebTransportWorkerStats::default());
}

/// Initialize the worker with the connection's buffer addresses and wire
/// format, from the `"init"` message the main thread posts.
///
/// # Safety
///
/// As for [`WorkerState::configure`]: `ring_buffer_ptr` and `regulator_ptr`
/// are each 0 or the address of a live buffer that outlives this worker.
pub(crate) unsafe fn worker_init(
    ring_buffer_ptr: usize,
    regulator_ptr: usize,
    buffer_size: usize,
    send_channels: u8,
    receive_channels: u8,
) {
    WORKER_STATE.with(|state| {
        // SAFETY: the caller's contract is `configure`'s.
        unsafe {
            state.borrow_mut().configure(
                ring_buffer_ptr,
                regulator_ptr,
                buffer_size,
                send_channels,
                receive_channels,
            );
        }
    });
}

/// Connect to a WebTransport server and start send/receive loops
/// 
/// This is an async function that:
/// 1. Establishes a WebTransport connection using browser's native API
/// 2. Starts parallel send and receive loops
/// 3. Returns when connection is closed or error occurs
pub(crate) async fn worker_connect(server_url: String) -> Result<(), JsValue> {
    // Mark as running
    WORKER_STATE.with(|state| {
        state.borrow().start();
    });

    let result = connect_and_spawn_loops(server_url).await;
    if result.is_err() {
        // No loops were spawned; undo `start()` so a following disconnect
        // does not wait on loops that will never run.
        let disconnect_requested = WORKER_STATE.with(|state| state.borrow().abort_start());
        if disconnect_requested {
            // `worker_disconnect` ran mid-connect, saw the loops as live, and
            // posted nothing; no loop exists to post the ack either.
            post_message_to_main(&JsValue::from_str("disconnected"));
        }
    }
    result
}

/// Everything in [`worker_connect`] after `start()`. Returns `Err` only
/// before the loops are spawned.
async fn connect_and_spawn_loops(server_url: String) -> Result<(), JsValue> {
    // Create WebTransport using browser's native API
    let transport = web_sys::WebTransport::new(&server_url)
        .map_err(|e| {
            web_sys::console::error_1(&format!("[WebTransport Worker] ❌ Failed to create WebTransport: {:?}", e).into());
            JsValue::from_str(&format!("Failed to create WebTransport: {:?}", e))
        })?;
    
    // Wait for connection to be ready
    JsFuture::from(transport.ready())
        .await
        .map_err(|e| {
            web_sys::console::error_1(&format!(
                "[WebTransport Worker] ❌ Connection failed: {:?}",
                e
            ).into());
            web_sys::console::error_1(&"[WebTransport Worker] 💡 Check: Is server listening on UDP 4464? Valid TLS cert? HTTP/3 enabled?".into());
            JsValue::from_str(&format!("WebTransport connection failed: {:?}", e))
        })?;
    
    // The session's datagram limit is known only now. Fit the send fpp to it
    // before the send loop exists, and tell the main thread (before the caller
    // posts "connected", so the value is there when the session publishes the
    // transport). A channel count that cannot fit even `MIN_FPP` fails the
    // connect loudly instead of dropping every packet.
    let datagrams = transport.datagrams();
    set_incoming_datagram_queue(&datagrams);
    let max_datagram_size = datagrams.max_datagram_size() as usize;
    let (preferred_fpp, send_channels) = WORKER_STATE.with(|state| {
        let state = state.borrow();
        (state.buffer_size, state.send_channels)
    });
    let fpp = match fit_send_fpp("WebTransport", max_datagram_size, send_channels, preferred_fpp) {
        Ok(fpp) => fpp,
        Err(e) => {
            transport.close();
            return Err(JsValue::from_str(e.message()));
        }
    };
    WORKER_STATE.with(|state| state.borrow_mut().set_send_fpp(fpp));
    post_message_to_main(&fpp_message(fpp, max_datagram_size));

    // Wrap transport in Rc<RefCell> for shared ownership
    let transport = Rc::new(RefCell::new(transport));

    // Clone for each loop
    let transport_send = transport.clone();
    let transport_recv = transport.clone();

    // Start send and receive loops as concurrent tasks    
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = send_loop(transport_send).await {
            web_sys::console::error_1(&format!("[WebTransport Worker] Send loop error: {:?}", e).into());
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = receive_loop(transport_recv).await {
            web_sys::console::error_1(&format!("[WebTransport Worker] Receive loop error: {:?}", e).into());
        }
    });
    
    Ok(())
}

/// The `fpp` message: the send fpp this worker settled on and the datagram
/// limit it was fitted to, for the main-thread transport to report.
fn fpp_message(fpp: usize, max_datagram_size: usize) -> JsValue {
    let obj = Object::new();
    let _ = Reflect::set(&obj, &"type".into(), &"fpp".into());
    let _ = Reflect::set(&obj, &"fpp".into(), &JsValue::from_f64(fpp as f64));
    let _ = Reflect::set(&obj, &"maxDatagramSize".into(), &JsValue::from_f64(max_datagram_size as f64));
    obj.into()
}

/// Disconnect from the server and stop all loops
///
/// Sets `running = false`, cancels any pending datagram `read()` so the
/// receive loop unblocks, and wakes any sleeper in `Atomics.waitAsync` on the
/// ring-buffer's has_data flag so the send loop notices immediately
/// (µs-scale) without relying on a polling timeout.
///
/// `"disconnected"` is posted later by `maybe_post_disconnected` once
/// **both** loops have exited (send flushes JackTrip exit packets first).
pub(crate) fn worker_disconnect() {
    // Clone out the Int32Array first so we don't hold the RefCell borrow across
    // the notify call (which also avoids lifetime issues with the inner borrow).
    let (array, idle) = WORKER_STATE.with(|state| {
        let state = state.borrow();
        state.stop();
        let cloned = state.has_data_int32_array.borrow().clone();
        (cloned, state.loops_idle())
    });
    if idle {
        // No loop exists to arm and post the ack (connect failed or never
        // ran), so ack now instead of leaving the caller on its fallback timer.
        post_message_to_main(&JsValue::from_str("disconnected"));
        return;
    }
    // Unblock a pending `reader.read()` so receive_loop can observe
    // running=false without waiting for the next datagram (~2.7 ms).
    cancel_datagram_reader();
    // Wake any Atomics.waitAsync sleeper on the has_data flag. The value of the
    // flag is unchanged; we're only sending a wake-up signal so the send loop's
    // awaited Promise resolves and it can observe running=false.
    if let Some(array) = array {
        let _ = js_sys::Atomics::notify(&array, 0);
    }
}

/// Get current worker statistics
pub(crate) fn worker_get_stats() -> WebTransportWorkerStats {
    STATS.with(|stats| stats.borrow().clone())
}

/// Send loop: reads from RingBuffer, sends QUIC datagrams
///
/// This loop runs continuously while connected, reading audio packets from
/// the RingBuffer and sending them as unreliable QUIC datagrams via the browser's API.
///
/// ## Event-Driven Wake-Up
///
/// When no data is available, the loop sleeps via `Atomics.waitAsync()`:
/// - AudioWorklet writes to RingBuffer and calls `Atomics.notify()`
/// - This worker wakes up immediately (microsecond precision)
/// - Zero CPU usage while idle
/// - The async wait properly yields the worker's JS event loop between
///   iterations, so control messages (e.g. `{type:"disconnect"}`) can be
///   dispatched promptly. `worker_disconnect()` additionally calls
///   `Atomics.notify` on the same flag to unblock the wait on shutdown
///   even if the AudioWorklet has stopped producing new data.
/// Assemble the next outgoing datagram from the ring buffer, or `None` when
/// there is nothing to send yet.
///
/// Returns the serialized JackTrip packet as a `Uint8Array` (ready to hand to
/// `WritableStreamDefaultWriter::write_with_chunk`) plus its byte length, and
/// advances the sequence number and timestamp once per packet *read out of the
/// ring buffer*. `None` covers every "don't send now" case: no ring buffer
/// configured, fewer than a full packet's worth of samples buffered, a losing
/// race with the reader, or a serialization failure. The first three leave the
/// counters untouched — spurious gaps in the sequence numbers make the
/// receiving regulator conceal packets that were never dropped.
///
/// Split out of [`send_loop`] so this per-packet step is reachable from tests
/// without a live `WebTransport` session.
fn build_next_packet(state: &WorkerState) -> Option<(Uint8Array, usize)> {
    // Sound shared borrow: `RingBuffer`'s read path is `&self`.
    let ring_buffer = state.ring_buffer_ptr.as_ref()?;

    let samples_needed = samples_per_packet(state.buffer_size, state.send_channels);
    if send_decision(ring_buffer.available(), samples_needed) == SendDecision::Wait {
        // A partial packet may remain with the flag still set; clear it or the
        // caller's `waitAsync` returns "not-equal" and spins.
        ring_buffer.arm_wakeup(samples_needed);
        return None;
    }

    // Read audio samples
    let mut audio_buffer = state.audio_buffer.borrow_mut();
    if !ring_buffer.read(&mut audio_buffer) {
        return None;
    }

    // Serialize packet
    let seq = state.sequence_number.fetch_add(1, Ordering::Relaxed);
    let ts = state.timestamp.fetch_add(state.buffer_size as u64, Ordering::Relaxed);

    let mut packet_buffer = state.packet_buffer.borrow_mut();
    match AudioPacket::serialize_samples_into(
        seq,
        ts,
        &audio_buffer,
        state.send_channels,
        state.receive_channels,
        &mut packet_buffer,
    ) {
        Ok(bytes_written) => {
            // Convert to Uint8Array for browser API
            let array = Uint8Array::new_with_length(bytes_written as u32);
            array.copy_from(&packet_buffer[..bytes_written]);
            Some((array, bytes_written))
        }
        Err(e) => {
            web_sys::console::error_1(&format!(
                "[WebTransport Worker] Serialize error: {:?}",
                e
            ).into());
            None
        }
    }
}

async fn send_loop(transport: Rc<RefCell<web_sys::WebTransport>>) -> Result<(), JsValue> {
    // Always record exit here so early errors (e.g. get_writer) cannot leave
    // `send_loop_exited` false and hang a pending disconnect ack.
    let (result, want_disconnect_ack) = send_loop_body(transport).await;
    mark_send_loop_exited(want_disconnect_ack);
    result
}

/// Returns `(result, want_disconnect_ack)`. `want_disconnect_ack` is true only
/// after a graceful exit-packet flush.
async fn send_loop_body(
    transport: Rc<RefCell<web_sys::WebTransport>>,
) -> (Result<(), JsValue>, bool) {
    let datagrams = transport.borrow().datagrams();
    let writer = match datagram_writer(&datagrams) {
        Ok(w) => w,
        Err(e) => {
            web_sys::console::error_1(&format!("[WebTransport Worker] ❌ Failed to get datagram writer: {:?}", e).into());
            // Nothing can ever be sent, so don't leave the connection
            // looking healthy.
            signal_connection_failed("Failed to get datagram writer");
            return (Err(e), false);
        }
    };

    // Tracks whether the loop exited due to a graceful worker_disconnect() call (as opposed
    // to a connection error). Only a graceful exit warrants sending an exit packet.
    let mut graceful_exit = false;

    loop {
        // Check if we should stop
        let running = WORKER_STATE.with(|state| state.borrow().is_running());
        if !running {
            graceful_exit = true;
            break;
        }

        // Try to read from ring buffer
        let packet_data = WORKER_STATE.with(|state| build_next_packet(&state.borrow()));

        if let Some((data, data_len)) = packet_data {
            // Send as unreliable datagram using browser API
            match JsFuture::from(writer.write_with_chunk(&data)).await {
                Ok(_) => {
                    // The session's stats read this counter; the worker-local
                    // STATS below only reach the worker's own reports.
                    WORKER_STATE.with(|state| {
                        if let Some(ring) = state.borrow().ring_buffer_ptr.as_ref() {
                            ring.record_packet_sent();
                        }
                    });
                    STATS.with(|stats| {
                        let mut s = stats.borrow_mut();
                        s.packets_sent += 1;
                        s.bytes_sent += data_len as u64;
                    });
                }
                Err(e) => {
                    STATS.with(|stats| {
                        stats.borrow_mut().send_errors += 1;
                    });
                    
                    // Check if this is a connection error
                    let error_str = format!("{:?}", e);
                    if error_str.contains("Connection lost") || error_str.contains("WebTransportError") {
                        web_sys::console::error_1(&format!(
                            "[WebTransport Worker] ❌ Connection lost in send loop: {:?}",
                            e
                        ).into());

                        // Stop the worker and notify the main thread (shared
                        // with the receive loop's error branch).
                        signal_connection_failed("Connection lost");

                        break;
                    }
                    
                    // For other errors, just log but don't fail - datagrams can be lost
                    web_sys::console::warn_1(&format!(
                        "[WebTransport Worker] Datagram send error: {:?}",
                        e
                    ).into());
                }
            }
        } else {
            // No data available. Sleep until the AudioWorklet signals new data
            // via `Atomics.notify`, or `worker_disconnect()` wakes us.
            //
            // We use `Atomics.waitAsync` (the async counterpart of `Atomics.wait`)
            // to get the best of both worlds:
            //   - µs-scale wake-up on `Atomics.notify` (same as sync `Atomics.wait`)
            //   - Zero idle CPU usage
            //   - The `.await` on the returned Promise properly returns `Pending`
            //     from `poll()`, handing control back to the JS event loop so
            //     queued macrotasks (like `onmessage` with a disconnect request)
            //     can be delivered. A plain sync `Atomics.wait` would not yield,
            //     starving the worker's event loop.
            //
            // `wait_async(array, 0, 0)` means: "sleep while array[0] == 0". When
            // the AudioWorklet writes new data it sets the flag to 1 and calls
            // `Atomics.notify`; `worker_disconnect()` also calls `Atomics.notify`
            // to wake us immediately on shutdown.
            let int32_array = WORKER_STATE.with(|state| {
                state.borrow().has_data_int32_array.borrow().clone()
            });
            if let Some(array) = int32_array {
                match js_sys::Atomics::wait_async(&array, 0, 0) {
                    Ok(result) => {
                        // Result shape: { async: bool, value: Promise | String }.
                        // If async=false, the value already changed — no wait needed.
                        let is_async = Reflect::get(&result, &"async".into())
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if is_async {
                            if let Ok(promise_val) = Reflect::get(&result, &"value".into()) {
                                if let Ok(promise) = promise_val.dyn_into::<js_sys::Promise>() {
                                    let _ = JsFuture::from(promise).await;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        // `waitAsync` not available on this agent — should be
                        // impossible for WebTransport-capable browsers, but fall
                        // back to a microtask yield so we at least make progress
                        // and don't starve the event loop.
                        let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::NULL)).await;
                    }
                }
            } else {
                // has_data_int32_array not initialized yet — yield and retry.
                let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::NULL)).await;
            }
        }
    }

    // On graceful disconnect: send two JackTrip exit packets (63-byte control
    // packets, all 0xFF) so the hub reclaims the client slot immediately. The
    // outer [`send_loop`] arms the disconnect ack; `"disconnected"` is posted
    // only once the receive loop has also exited (see
    // [`maybe_post_disconnected`]).
    if graceful_exit {
        let exit_bytes = make_exit_packet();
        let array = Uint8Array::new_with_length(exit_bytes.len() as u32);
        array.copy_from(&exit_bytes);
        let _ = JsFuture::from(writer.write_with_chunk(&array)).await; // best-effort
        let _ = JsFuture::from(writer.write_with_chunk(&array)).await; // best-effort
    }

    (Ok(()), graceful_exit)
}

/// Outcome of reading one item from the datagram
/// `ReadableStreamDefaultReader`.
#[derive(Debug)]
enum DatagramRead {
    /// The stream signalled `done` — the receive loop should stop.
    Done,
    /// A datagram's bytes, ready to hand to [`handle_datagram`].
    Bytes(Vec<u8>),
}

/// Parse the `{ done, value }` object yielded by `reader.read()` into a
/// [`DatagramRead`].
///
/// - `done == true` → [`DatagramRead::Done`] (stream closed).
/// - a `Uint8Array` value → [`DatagramRead::Bytes`] copied out of the view.
/// - any other value → the typed `"Expected Uint8Array"` error, so the receive
///   loop surfaces it the same way it would a malformed stream item.
///
/// Lifted out of [`receive_loop`] so the done / value / non-`Uint8Array`
/// branches are addressable from a browser unit test.
fn parse_read_result(result: &JsValue) -> Result<DatagramRead, JsValue> {
    let done = Reflect::get(result, &"done".into())
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if done {
        return Ok(DatagramRead::Done);
    }

    let value = Reflect::get(result, &"value".into())?;
    let array = value.dyn_into::<Uint8Array>().map_err(|e| {
        web_sys::console::error_1(&format!("[WebTransport Worker] ❌ Expected Uint8Array, got: {:?}", e).into());
        JsValue::from_str("Expected Uint8Array")
    })?;

    let data_len = array.length() as usize;
    let mut data = vec![0u8; data_len];
    array.copy_to(&mut data);
    Ok(DatagramRead::Bytes(data))
}

/// Receive loop: receives QUIC datagrams, writes to Regulator
///
/// This loop runs continuously while connected, receiving audio packets as
/// unreliable QUIC datagrams via the browser's API and writing them to the
/// Regulator. On every exit path it calls [`mark_receive_loop_exited`] so a
/// graceful disconnect ack can wait for this loop, not only the send loop.
async fn receive_loop(transport: Rc<RefCell<web_sys::WebTransport>>) -> Result<(), JsValue> {
    // Get the readable datagram stream
    let datagrams = transport.borrow().datagrams();
    let readable = datagrams.readable();

    // get_reader() returns Object, cast to ReadableStreamDefaultReader
    let reader: web_sys::ReadableStreamDefaultReader = readable.get_reader().unchecked_into();
    // Stash a handle so `worker_disconnect` / connection-lost can cancel a
    // pending `read()` (same JS object as the local `reader`).
    WORKER_STATE.with(|state| {
        *state.borrow().datagram_reader.borrow_mut() = Some(reader.clone());
    });

    let result = receive_loop_body(&reader).await;

    mark_receive_loop_exited();
    result
}

/// Body of [`receive_loop`], separated so the exit marker always runs.
async fn receive_loop_body(
    reader: &web_sys::ReadableStreamDefaultReader,
) -> Result<(), JsValue> {
    loop {
        // Check if we should stop
        let running = WORKER_STATE.with(|state| state.borrow().is_running());
        if !running {
            break;
        }

        // Read next datagram (event-driven, not polling!)
        let read_result = JsFuture::from(reader.read()).await;

        match read_result {
            Ok(result) => {
                // Parse the {done, value} item: stop on `done`, surface a typed
                // error on a non-Uint8Array value, otherwise get the bytes.
                let data = match parse_read_result(&result)? {
                    DatagramRead::Done => break,
                    DatagramRead::Bytes(data) => data,
                };

                // Re-check `running` after the await: disconnect may have
                // cleared it while this read was pending. Without this check
                // we would push into the Regulator after the session has been
                // told the worker is quiescent (WEB-67).
                let still_running =
                    WORKER_STATE.with(|state| state.borrow().is_running());

                let keep_going = WORKER_STATE.with(|state| {
                    let state = state.borrow();

                    // SAFETY: pointer lifecycle is owned by WebTripSession; the
                    // pointee is reached via `&Regulator` (SPSC interior mutability).
                    let regulator = state.regulator_ptr.as_ref();
                    let mut samples = state.samples_buffer.borrow_mut();
                    STATS.with(|stats| {
                        deliver_datagram_if_running(
                            still_running,
                            &data,
                            regulator,
                            &mut samples,
                            &mut stats.borrow_mut(),
                            crate::now_ms(),
                        )
                    })
                });
                if !keep_going {
                    break;
                }
            }
            Err(e) => {
                // Check if this is a normal close or an error. `cancel()` on
                // disconnect also lands here; treat !running as clean exit.
                let running = WORKER_STATE.with(|state| state.borrow().is_running());
                if !running {
                    // Normal shutdown (including cancelled pending read)
                    break;
                }

                web_sys::console::error_1(&format!(
                    "[WebTransport Worker] ❌ Datagram receive error: {:?}",
                    e
                ).into());
                STATS.with(|stats| {
                    stats.borrow_mut().receive_errors += 1;
                });

                // Stop the worker and notify the main thread of the lost
                // connection (shared with the send loop's error branch).
                signal_connection_failed("Connection lost");

                // For connection errors, break the loop
                break;
            }
        }
    }

    Ok(())
}

/// Runs once in every agent that instantiates the module (the page, this
/// worker, the AudioWorklet), as wasm-bindgen's start function. It only
/// installs the panic hook; the worker's message handling is wired by
/// `webtransport_worker.js`, which forwards each message to
/// `handleWorkerMessage`.
#[wasm_bindgen(start)]
pub fn worker_main() {
    // Set up panic hook for better error messages
    console_error_panic_hook::set_once();
    
    // Note: Message handling is set up from JavaScript glue code
    // This function just ensures the WASM module is ready
}

/// Internal: called by the bundled `webtransport_worker.js` for each message
/// from the main thread; not part of the public API.
///
/// Message types:
/// - { type: "init", ringBufferPtr, regulatorPtr, bufferSize, sendChannels, receiveChannels }
/// - { type: "connect", serverUrl }
/// - { type: "disconnect" }
/// - { type: "getStats" }
#[doc(hidden)]
#[wasm_bindgen(js_name = handleWorkerMessage)]
pub fn handle_worker_message(msg: JsValue) -> js_sys::Promise {
    let msg_type = Reflect::get(&msg, &"type".into())
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();

    match msg_type.as_str() {
        "init" => {
            let ring_ptr = Reflect::get(&msg, &"ringBufferPtr".into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as usize;
            let reg_ptr = Reflect::get(&msg, &"regulatorPtr".into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as usize;
            let buffer_size = Reflect::get(&msg, &"bufferSize".into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(128.0) as usize;
            let send_channels = Reflect::get(&msg, &"sendChannels".into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(1.0) as u8;
            let receive_channels = Reflect::get(&msg, &"receiveChannels".into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(2.0) as u8;

            // SAFETY: the `"init"` message is posted by `webtransport.rs` on the
            // main thread with the addresses of the connection's `StreamBuffers`
            // (`AudioBufferConfig`), which the session keeps alive, live then
            // retired, until this worker has been terminated.
            unsafe { worker_init(ring_ptr, reg_ptr, buffer_size, send_channels, receive_channels) };
            
            // Post ready message to main thread
            post_message_to_main(&JsValue::from_str("ready"));

            js_sys::Promise::resolve(&JsValue::from_str("ready"))
        }
        "connect" => {
            let server_url = Reflect::get(&msg, &"serverUrl".into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();

            // Return a promise that resolves when connected
            wasm_bindgen_futures::future_to_promise(async move {
                worker_connect(server_url).await?;
                
                // Post connected message to main thread
                post_message_to_main(&JsValue::from_str("connected"));
                
                Ok(JsValue::from_str("connected"))
            })
        }
        "disconnect" => {
            // Signal both loops to stop. The send loop flushes JackTrip exit
            // packets; `"disconnected"` is posted only after *both* loops exit.
            worker_disconnect();

            js_sys::Promise::resolve(&JsValue::from_str("ok"))
        }
        "getStats" => {
            let stats = worker_get_stats();
            let obj = Object::new();
            let _ = Reflect::set(&obj, &"type".into(), &"stats".into());
            let _ = Reflect::set(&obj, &"packetsSent".into(), &JsValue::from_f64(stats.packets_sent as f64));
            let _ = Reflect::set(&obj, &"packetsReceived".into(), &JsValue::from_f64(stats.packets_received as f64));
            let _ = Reflect::set(&obj, &"bytesSent".into(), &JsValue::from_f64(stats.bytes_sent as f64));
            let _ = Reflect::set(&obj, &"bytesReceived".into(), &JsValue::from_f64(stats.bytes_received as f64));
            let _ = Reflect::set(&obj, &"sendErrors".into(), &JsValue::from_f64(stats.send_errors as f64));
            let _ = Reflect::set(&obj, &"receiveErrors".into(), &JsValue::from_f64(stats.receive_errors as f64));
            
            // Post stats to main thread
            post_message_to_main(&obj);
            
            js_sys::Promise::resolve(&JsValue::from(obj))
        }
        _ => {
            let error_msg = format!("Unknown message type: {}", msg_type);
            web_sys::console::warn_1(&format!("[WebTransport Worker] {}", error_msg).into());
            
            // Post error to main thread
            let error_obj = Object::new();
            let _ = Reflect::set(&error_obj, &"type".into(), &"error".into());
            let _ = Reflect::set(&error_obj, &"error".into(), &JsValue::from_str(&error_msg));
            post_message_to_main(&error_obj);
            
            js_sys::Promise::reject(&JsValue::from_str(&error_msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use webtrip_core::stream::regulator::JitterBuffer;
    use super::*;
    use webtrip_core::network::protocol::HEADER_SIZE;

    // --- send_decision ("process vs wait") ---

    #[test]
    fn send_decision_boundary() {
        // Exactly enough samples (>= is inclusive) → Process; one short → Wait.
        let needed = samples_per_packet(128, 2); // 256
        assert_eq!(send_decision(needed, needed), SendDecision::Process);
        assert_eq!(send_decision(needed - 1, needed), SendDecision::Wait);
    }

    // --- classify_receive_error (deserialize-error rate threshold) ------------

    #[test]
    fn classify_receive_error_isolated_below_threshold() {
        // Fewer than the 10-error floor is always isolated, regardless of rate.
        assert_eq!(classify_receive_error(0, 0), ReceiveErrorLevel::Isolated);
        assert_eq!(classify_receive_error(1, 1), ReceiveErrorLevel::Isolated);
        assert_eq!(classify_receive_error(10, 10), ReceiveErrorLevel::Isolated);
        // >10 errors but with packets_received == 0 must not divide by zero.
        assert_eq!(classify_receive_error(11, 0), ReceiveErrorLevel::Isolated);
    }

    #[test]
    fn classify_receive_error_high_rate_above_both_thresholds() {
        // >10 errors AND >50% error rate trips the high-rate warning.
        assert_eq!(classify_receive_error(11, 20), ReceiveErrorLevel::HighRate);
        assert_eq!(classify_receive_error(100, 100), ReceiveErrorLevel::HighRate);
    }

    #[test]
    fn classify_receive_error_high_count_but_low_rate_is_isolated() {
        // Many errors but a healthy majority of good packets (≤50% rate) stays
        // isolated — exactly 50% is not "high".
        assert_eq!(classify_receive_error(50, 100), ReceiveErrorLevel::Isolated);
        assert_eq!(classify_receive_error(11, 1000), ReceiveErrorLevel::Isolated);
    }

    // --- deliver_datagram_if_running / disconnect ack (WEB-67) ---------------

    /// Receive-loop body: when `running` was cleared after the read was issued
    /// (disconnect during a pending `reader.read()`), the datagram must not be
    /// pushed and the loop must stop.
    #[test]
    fn deliver_datagram_skips_push_when_running_cleared_after_read() {
        let regulator = Regulator::with_params(1, 128, 48_000, JitterBuffer::Fixed { tolerance_ms: 5.0 });
        let mut samples = Vec::new();
        let mut stats = WebTransportWorkerStats::default();
        let audio: Vec<f32> = (0..128).map(|i| (i as f32) / 128.0).collect();
        let datagram = AudioPacket::mono(1, 0, audio).serialize().unwrap();

        let keep_going = deliver_datagram_if_running(
            false, // running cleared while the read was pending
            &datagram,
            Some(&regulator),
            &mut samples,
            &mut stats,
            0.0,
        );

        assert!(!keep_going, "loop must exit when running is false after read");
        assert_eq!(
            stats.packets_received, 0,
            "handle_datagram must not run — no accounting, no push"
        );
        assert!(
            !regulator.is_initialized(),
            "regulator must stay untouched (no push after disconnect)"
        );
    }

    /// Symmetric case: still running after the read → deliver as usual.
    #[test]
    fn deliver_datagram_pushes_when_still_running_after_read() {
        let regulator = Regulator::with_params(1, 128, 48_000, JitterBuffer::Fixed { tolerance_ms: 5.0 });
        let mut samples = Vec::new();
        let mut stats = WebTransportWorkerStats::default();
        let audio: Vec<f32> = (0..128).map(|i| (i as f32) / 128.0).collect();
        let datagram = AudioPacket::mono(1, 0, audio).serialize().unwrap();

        let keep_going = deliver_datagram_if_running(
            true,
            &datagram,
            Some(&regulator),
            &mut samples,
            &mut stats,
            0.0,
        );

        assert!(keep_going);
        assert_eq!(stats.packets_received, 1);
        assert!(regulator.is_initialized());
    }

    /// `"disconnected"` is posted only when the graceful ack is armed *and*
    /// both loops have exited — every other combination must stay silent.
    #[test]
    fn disconnect_ack_requires_both_loops_and_pending_flag() {
        let cases = [
            // (pending, send_exited, recv_exited, expect_post)
            (false, true, true, false),
            (true, false, true, false),
            (true, true, false, false),
            (true, false, false, false),
            (true, true, true, true),
        ];
        for (pending, send_done, recv_done, expect) in cases {
            assert_eq!(
                should_post_disconnected(pending, send_done, recv_done),
                expect,
                "pending={pending} send={send_done} recv={recv_done}"
            );
        }
    }

    // --- handle_datagram (deserialize -> Regulator::push + error accounting) --

    #[test]
    fn handle_datagram_valid_pushes_to_regulator_and_counts() {
        // Constructed for 2 channels; the datagram below is mono. Before the
        // regulator adopted its channel count from the peer, this fixture
        // reproduced the production bug: the local toggle's channel count
        // permanently silenced a peer whose count differed from it.
        let regulator = Regulator::with_params(2, 128, 48_000, JitterBuffer::Fixed { tolerance_ms: 5.0 });
        let mut samples = Vec::new();
        let mut stats = WebTransportWorkerStats::default();
        assert!(!regulator.is_initialized());

        // Build a valid datagram with the shared serializer (no wire-format
        // duplication) and feed it through the per-datagram body.
        let audio: Vec<f32> = (0..128).map(|i| (i as f32) / 128.0).collect();
        let datagram = AudioPacket::mono(5, 0, audio).serialize().unwrap();

        handle_datagram(&datagram, Some(&regulator), &mut samples, &mut stats, 0.0);

        // The decoded packet reached the regulator (initialized + seq recorded),
        // adopting the peer's mono count rather than being rejected for
        // disagreeing with local construction.
        assert!(
            regulator.is_initialized(),
            "a valid datagram must be pushed into the regulator"
        );
        assert_eq!(regulator.channels(), 1, "first packet must adopt the peer's channel count");
        assert_eq!(regulator.stats().last_seq_received, 5);
        assert_eq!(regulator.stats().packets_rejected, 0);
        // Stats account for the received packet, no errors.
        assert_eq!(stats.packets_received, 1);
        assert_eq!(stats.bytes_received, datagram.len() as u64);
        assert_eq!(stats.receive_errors, 0);

        // A follow-up datagram claiming a different channel count than the
        // now-adopted stream is rejected by the regulator (not re-adopted),
        // so it must not move `last_seq_received` — though `handle_datagram`
        // still counts it, since deserialization itself succeeded.
        let audio2: Vec<f32> = (0..128).map(|i| (i as f32) / 128.0).collect();
        let stereo: Vec<f32> = audio2.iter().flat_map(|&s| [s, s]).collect();
        let datagram2 = AudioPacket::stereo(6, 0, stereo).serialize().unwrap();
        handle_datagram(&datagram2, Some(&regulator), &mut samples, &mut stats, 0.0);

        assert_eq!(stats.packets_received, 2);
        assert_eq!(
            regulator.stats().last_seq_received, 5,
            "a rejected packet must not move last_seq_received"
        );
        assert_eq!(
            regulator.stats().packets_rejected, 1,
            "a mid-stream channel-count mismatch must be counted as a rejection"
        );
    }

    #[test]
    fn handle_datagram_corrupt_counts_error_and_skips_push() {
        let regulator = Regulator::new();
        let mut samples = Vec::new();
        let mut stats = WebTransportWorkerStats::default();

        // Too short to contain even the 16-byte header → deserialize fails.
        let garbage = [0u8; 4];
        handle_datagram(&garbage, Some(&regulator), &mut samples, &mut stats, 0.0);

        assert!(
            !regulator.is_initialized(),
            "a corrupt datagram must not be pushed into the regulator"
        );
        assert_eq!(stats.packets_received, 1, "the packet is still counted");
        assert_eq!(stats.bytes_received, garbage.len() as u64);
        assert_eq!(stats.receive_errors, 1, "the deserialize error is recorded");
    }

    #[test]
    fn handle_datagram_without_regulator_still_counts() {
        // During an init/teardown race the regulator pointer can be null. The
        // datagram must still be counted for stats visibility, but with nowhere
        // to deliver audio there is no deserialize attempt (so no receive_error
        // either, even for a malformed datagram) — matching the original
        // pre-refactor behavior.
        let mut samples = Vec::new();
        let mut stats = WebTransportWorkerStats::default();

        let garbage = [0u8; 4];
        handle_datagram(&garbage, None, &mut samples, &mut stats, 0.0);

        assert_eq!(stats.packets_received, 1, "the packet is still counted");
        assert_eq!(stats.bytes_received, garbage.len() as u64);
        assert_eq!(
            stats.receive_errors, 0,
            "no regulator means no deserialize attempt, so no error is recorded"
        );
    }

    /// Regression (PR #118 review): `worker_connect` calls `start()` before
    /// fitting the send fpp; a failed fit returned without spawning loops, so
    /// `loops_idle()` stayed false and `worker_disconnect` never acked.
    #[test]
    fn abort_start_restores_idle_loops_after_failed_connect() {
        let state = WorkerState::new();
        assert!(state.loops_idle(), "fresh worker has no live loops");

        state.start();
        assert!(!state.loops_idle(), "start() marks loops as about to run");

        assert!(
            !state.abort_start(),
            "no disconnect arrived, so no ack is owed"
        );
        assert!(state.loops_idle());
        assert!(!state.is_running());

        // Regression (PR #118 review): `worker_disconnect` landing while the
        // connect is still awaiting `ready()` sees live loops and posts no
        // ack; the failing connect must report that the ack is now owed.
        state.start();
        state.stop();
        assert!(state.abort_start(), "disconnect during connect owes the ack");
        assert!(state.loops_idle());
    }

    // ── Browser tests (worker-side #[wasm_bindgen] entry points) ──────────────
    //
    // These call the worker entry points directly in headless Chrome via
    // `npm run test:wasm`. The per-binary `run_in_browser` opt-in lives once in
    // `crate::test_support`. `post_message_to_main()` is private and can't be
    // spied on (and in the test's window context its DedicatedWorkerGlobalScope
    // post is a swallowed no-op), so routing is asserted via each entry point's
    // returned `Promise`/value. The server-dependent paths — `worker_connect()`,
    // `send_loop()`, `receive_loop()` — need a live HTTP/3 server and the
    // shared-memory ring-buffer harness, so they are intentionally not covered.

    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test;

    /// Build a plain JS message object (`{ key: value, … }`) for the worker
    /// entry points, mirroring the postMessage payloads the main thread sends.
    #[cfg(target_arch = "wasm32")]
    fn worker_message(fields: &[(&str, JsValue)]) -> JsValue {
        let obj = Object::new();
        for (key, value) in fields {
            Reflect::set(&obj, &(*key).into(), value).expect("Reflect::set on a fresh object");
        }
        obj.into()
    }

    /// `handle_worker_message()` with an `"init"` payload routes to `worker_init`
    /// and resolves its `Promise` with `"ready"`.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn handle_worker_message_init_resolves_ready() {
        let msg = worker_message(&[
            ("type", JsValue::from_str("init")),
            ("ringBufferPtr", JsValue::from_f64(0.0)),
            ("regulatorPtr", JsValue::from_f64(0.0)),
            ("bufferSize", JsValue::from_f64(128.0)),
            ("sendChannels", JsValue::from_f64(1.0)),
            ("receiveChannels", JsValue::from_f64(2.0)),
        ]);

        let result = JsFuture::from(handle_worker_message(msg))
            .await
            .expect("init message routing should resolve");
        assert_eq!(result.as_string().as_deref(), Some("ready"));
    }

    /// `handle_worker_message()` with a `"getStats"` payload routes to
    /// `worker_get_stats` and resolves with the stats object (zeroed here).
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn handle_worker_message_get_stats_resolves_stats_object() {
        // SAFETY: null addresses point at nothing.
        unsafe { worker_init(0, 0, 128, 1, 2) };

        let msg = worker_message(&[("type", JsValue::from_str("getStats"))]);
        let result = JsFuture::from(handle_worker_message(msg))
            .await
            .expect("getStats message routing should resolve");

        assert_eq!(
            Reflect::get(&result, &"type".into())
                .unwrap()
                .as_string()
                .as_deref(),
            Some("stats")
        );
        // Assert every numeric field of the JS stats mapping (not just a subset)
        // so a regression in any single `Reflect::set` in the getStats route is
        // caught. All are zero because no packets have flowed.
        for field in [
            "packetsSent",
            "packetsReceived",
            "bytesSent",
            "bytesReceived",
            "sendErrors",
            "receiveErrors",
        ] {
            assert_eq!(
                Reflect::get(&result, &field.into()).unwrap().as_f64(),
                Some(0.0),
                "stats field {field} should be present and zeroed"
            );
        }
    }

    /// `handle_worker_message()` with a `"disconnect"` payload routes to
    /// `worker_disconnect` and resolves with `"ok"`. With null buffers the
    /// `has_data` `Int32Array` is `None`, so the `Atomics.notify` is skipped.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn handle_worker_message_disconnect_resolves_ok() {
        // SAFETY: null addresses point at nothing.
        unsafe { worker_init(0, 0, 128, 1, 2) };

        let msg = worker_message(&[("type", JsValue::from_str("disconnect"))]);
        let result = JsFuture::from(handle_worker_message(msg))
            .await
            .expect("disconnect message routing should resolve");
        assert_eq!(result.as_string().as_deref(), Some("ok"));
    }

    /// An unrecognized message type rejects the returned `Promise` with a
    /// descriptive error rather than silently succeeding.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn handle_worker_message_unknown_type_rejects() {
        let msg = worker_message(&[("type", JsValue::from_str("bogus"))]);

        let err = JsFuture::from(handle_worker_message(msg))
            .await
            .expect_err("an unknown message type must reject");
        assert!(
            err.as_string().unwrap_or_default().contains("Unknown message type"),
            "rejection should describe the unknown message type, got: {err:?}"
        );
    }

    // ── Server-free worker config / lifecycle (web_sys) ──────────────────────
    //
    // These cover the slices of `configure()`/`worker_disconnect()` that the
    // routing tests above (which only ever pass null buffer pointers, skipping
    // the `has_data` Int32Array setup) leave unhit, without touching the
    // server-bound loops. The tests here use a *real* `RingBuffer`/`Regulator`
    // so the non-null branch and the buffer sizing/pointer-storage are actually
    // asserted. The live `worker_connect`/`send_loop`/`receive_loop` paths
    // still need an HTTP/3 server and stay out of scope.

    /// `configure()` with a real (non-null) ring buffer must size the reusable
    /// audio/packet buffers from `buffer_size * send_channels`, store both
    /// buffer pointers, and register the `has_data` `Int32Array` view used by
    /// the send loop's `Atomics.waitAsync`. Run on a *local* `WorkerState` so
    /// it can't perturb the thread-local `WORKER_STATE` other tests share.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn configure_sizes_buffers_and_stores_pointers() {
        let ring = RingBuffer::new();
        let mut regulator = Regulator::new();
        let ring_ptr = &ring as *const RingBuffer as usize;
        let reg_ptr = &mut regulator as *mut Regulator as usize;

        // Send and receive differ so sizing by the wrong one (receive) fails.
        let buffer_size: usize = 64;
        let send_channels: u8 = 3;
        let receive_channels: u8 = 2;
        let samples_per_packet = buffer_size * send_channels as usize;

        let mut state = WorkerState::new();
        // SAFETY: `ring` and `regulator` are stack locals that outlive `state`.
        unsafe { state.configure(ring_ptr, reg_ptr, buffer_size, send_channels, receive_channels) };

        assert_eq!(state.ring_buffer_ptr.addr(), ring_ptr, "ring buffer pointer must be stored");
        assert_eq!(state.regulator_ptr.addr(), reg_ptr, "regulator pointer must be stored");
        assert_eq!(state.buffer_size, buffer_size);
        assert_eq!(state.send_channels, send_channels);
        assert_eq!(state.receive_channels, receive_channels);
        assert_eq!(
            state.audio_buffer.borrow().len(),
            samples_per_packet,
            "audio buffer must be sized buffer_size * send_channels"
        );
        assert_eq!(
            state.packet_buffer.borrow().len(),
            HEADER_SIZE + samples_per_packet * 2,
            "packet buffer must be sized to header + 16-bit payload"
        );
        assert!(
            state.has_data_int32_array.borrow().is_some(),
            "non-null ring buffer must register the has_data Int32Array view"
        );

        // Keep the backing buffers alive until after configure has read them.
        drop(ring);
        drop(regulator);
    }

    /// `build_next_packet` — the send loop's per-packet step — must withhold a
    /// packet until a full `buffer_size * channels` frame is buffered, then
    /// serialize exactly that frame and advance the sequence number by 1 and the
    /// timestamp by `buffer_size` per packet.
    ///
    /// Driving it with a real `RingBuffer` covers what the pure `send_decision`
    /// test can't: that the assembled bytes really are the samples that were
    /// written, and that the counters advance per *packet* (a `+= 1` on the
    /// timestamp, or an increment on every loop iteration rather than every
    /// packet, would desynchronize the receiver's jitter buffer).
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn build_next_packet_serializes_full_frames_and_advances_counters() {
        let ring = RingBuffer::new();
        let mut regulator = Regulator::new();
        let buffer_size: usize = 64;
        let send_channels: u8 = 2;
        let receive_channels: u8 = 4;
        let frame = buffer_size * send_channels as usize;

        let mut state = WorkerState::new();
        // SAFETY: `ring` and `regulator` are stack locals that outlive `state`.
        unsafe {
            state.configure(
                &ring as *const RingBuffer as usize,
                &mut regulator as *mut Regulator as usize,
                buffer_size,
                send_channels,
                receive_channels,
            );
        }

        // Empty ring buffer → nothing to send, counters untouched.
        assert!(build_next_packet(&state).is_none(), "an empty ring buffer must not produce a packet");

        ring.set_streaming(true);

        // One sample short of a full frame → still nothing to send.
        let partial: Vec<f32> = vec![0.25; frame - 1];
        assert!(ring.write(&partial), "ring buffer write should succeed");
        assert!(
            build_next_packet(&state).is_none(),
            "a partial frame must not be sent"
        );
        assert_eq!(
            state.sequence_number.load(Ordering::Relaxed),
            0,
            "withheld packets must not consume a sequence number"
        );
        // Regression: waiting on a partial frame must clear the has-data flag,
        // or the send loop's `waitAsync` returns "not-equal" and spins.
        assert_eq!(ring.has_data_flag(), 0, "a withheld partial frame must leave the flag clear");

        // Top the buffer up to two full frames and drain both.
        let rest: Vec<f32> = (0..frame + 1).map(|i| i as f32 / 1000.0).collect();
        assert!(ring.write(&rest), "ring buffer write should succeed");

        let (first, first_len) = build_next_packet(&state).expect("a full frame must produce a packet");
        let (_second, second_len) =
            build_next_packet(&state).expect("the second full frame must produce a packet");
        assert!(
            build_next_packet(&state).is_none(),
            "the ring buffer is drained: no third packet"
        );

        assert_eq!(
            first_len,
            HEADER_SIZE + frame * 2,
            "a packet is the header plus one 16-bit sample per channel-sample"
        );
        assert_eq!(second_len, first_len);
        assert_eq!(first.length() as usize, first_len, "the Uint8Array must be exactly the packet");

        // The first packet carries the samples written first (0.25 repeated),
        // proving the ring buffer's contents — not a stale reusable buffer —
        // were serialized.
        let mut bytes = vec![0u8; first_len];
        first.copy_to(&mut bytes);
        let packet = AudioPacket::deserialize(&bytes).expect("the assembled packet must deserialize");
        assert_eq!(packet.samples.len(), frame);
        // 0.25 survives the f32 → i16 → f32 round trip within one LSB.
        assert!(
            packet.samples[..frame - 1].iter().all(|s| (s - 0.25).abs() < 1e-4),
            "the first packet must carry the first-written samples"
        );
        assert_eq!(packet.header.sequence_number, 0);
        assert_eq!(packet.header.timestamp, 0);
        assert_eq!(
            packet.header.num_incoming_channels, receive_channels,
            "the worker must advertise the configured receive count, not echo the send count"
        );

        // Counters advanced once per packet, not once per sample or iteration.
        assert_eq!(state.sequence_number.load(Ordering::Relaxed), 2);
        assert_eq!(state.timestamp.load(Ordering::Relaxed), 2 * buffer_size as u64);

        drop(ring);
        drop(regulator);
    }

    /// `worker_disconnect()` with no live connection must flip the running flag
    /// off and fire the `Atomics.notify` wake-up without panicking, and be
    /// idempotent on a second call. Configured with a real ring buffer so the
    /// `has_data` array is `Some` and the notify branch (skipped by the
    /// null-buffer T20 disconnect test) actually runs.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn worker_disconnect_stops_and_notifies_idempotently() {
        let ring = RingBuffer::new();
        let mut regulator = Regulator::new();
        let ring_ptr = &ring as *const RingBuffer as usize;
        let reg_ptr = &mut regulator as *mut Regulator as usize;

        WORKER_STATE.with(|state| {
            // SAFETY: `ring` and `regulator` outlive this test, which resets
            // the shared state to null pointers below before they drop.
            unsafe { state.borrow_mut().configure(ring_ptr, reg_ptr, 128, 1, 2) };
            state.borrow().start();
        });
        assert!(
            WORKER_STATE.with(|s| s.borrow().is_running()),
            "state should be running after start()"
        );

        worker_disconnect();
        assert!(
            !WORKER_STATE.with(|s| s.borrow().is_running()),
            "disconnect must clear the running flag"
        );

        // Idempotent: a second disconnect is a harmless no-op.
        worker_disconnect();
        assert!(!WORKER_STATE.with(|s| s.borrow().is_running()));

        // Reset the shared state back to null pointers before the backing
        // buffers drop, so no later test can observe dangling pointers or
        // notify on a stale `Int32Array`. `configure()` with a null ring
        // buffer also clears the cached has_data view.
        // SAFETY: null addresses point at nothing.
        WORKER_STATE.with(|state| unsafe { state.borrow_mut().configure(0, 0, 128, 1, 2) });
        assert!(
            WORKER_STATE.with(|s| s.borrow().has_data_int32_array.borrow().is_none()),
            "re-configure with a null ring buffer must clear the cached has_data view"
        );
        drop(ring);
        drop(regulator);
    }

    // ── Browser tests (send-loop datagram writer) ─────────────────────────────

    /// A stand-in `WebTransport` whose `datagrams` has the stream shapes named
    /// by `shape` (a JS function body that fills `d` using `sink(name)`, a
    /// `WritableStream` recording each chunk's length as `name:len`).
    #[cfg(target_arch = "wasm32")]
    fn fake_transport(shape: &str, log: &js_sys::Array) -> Rc<RefCell<web_sys::WebTransport>> {
        let body = format!(
            "const sink = name => new WritableStream({{ write(c) {{ log.push(name + ':' + c.byteLength); }} }}); \
             const d = {{}}; {shape} return {{ datagrams: d }};"
        );
        let transport = js_sys::Function::new_with_args("log", &body)
            .call1(&JsValue::NULL, log)
            .expect("fake transport");
        Rc::new(RefCell::new(transport.unchecked_into()))
    }

    /// The datagram send stream comes from `createWritable()` where the browser
    /// has it (Safari has no `writable` attribute, and the spec dropped it),
    /// else from `writable`. A graceful exit writes the two exit packets, which
    /// shows which stream the loop wrote to.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn send_loop_writes_to_the_stream_the_browser_provides() {
        let create = "d.createWritable = function () { if (this !== d) throw new Error('this'); return sink('created'); };";
        let attribute = "d.writable = sink('attribute');";
        let both = format!("{create} {attribute}");
        for (shape, expected) in [(create, "created"), (attribute, "attribute"), (both.as_str(), "created")] {
            let log = js_sys::Array::new();
            // Not running, so the loop goes straight to its graceful exit.
            send_loop(fake_transport(shape, &log))
                .await
                .unwrap_or_else(|e| panic!("{shape}: {e:?}"));
            let written: Vec<_> = log.iter().filter_map(|v| v.as_string()).collect();
            let packet = format!("{expected}:{}", make_exit_packet().len());
            assert_eq!(written, [packet.clone(), packet], "{shape}");
        }
    }

    /// With no way to get a writer nothing can ever be sent, so the connection
    /// must be reported as failed rather than left looking connected.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn send_loop_without_a_writer_fails_the_connection() {
        let global = js_sys::global();
        let original = Reflect::get(&global, &"postMessage".into()).unwrap();
        let posted = js_sys::Array::new();
        let spy = js_sys::Function::new_with_args("posted", "return m => posted.push(m);")
            .call1(&JsValue::NULL, &posted)
            .unwrap();
        Reflect::set(&global, &"postMessage".into(), &spy).unwrap();

        WORKER_STATE.with(|state| state.borrow().start());
        let result = send_loop(fake_transport("", &js_sys::Array::new())).await;
        let running = WORKER_STATE.with(|state| state.borrow().is_running());

        Reflect::set(&global, &"postMessage".into(), &original).unwrap();
        // No receive loop was spawned here; return the shared state to idle.
        WORKER_STATE.with(|state| state.borrow().abort_start());

        assert!(result.is_err());
        assert!(!running, "the receive loop must be told to stop");
        let error = posted
            .iter()
            .find(|m| Reflect::get(m, &"type".into()).ok().and_then(|v| v.as_string()).as_deref() == Some("error"));
        assert!(error.is_some(), "the main thread must be told the connection failed");
    }

    // ── Browser tests (receive-loop datagram read parsing) ────────────────────
    //
    // `parse_read_result` is the part of `receive_loop` that doesn't need a
    // live HTTP/3 server: the `{done, value}` item parsing (including the
    // non-`Uint8Array` typed-error branch). It uses `web_sys`/`js_sys` types,
    // so it runs in headless Chrome. The end-to-end deserialize →
    // `Regulator::push` body (`handle_datagram`) is covered natively above.

    /// `parse_read_result` maps a `{ done: true }` stream item to
    /// `DatagramRead::Done` so the receive loop stops.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn parse_read_result_done_stops_loop() {
        let result = worker_message(&[("done", JsValue::from_bool(true))]);
        match parse_read_result(&result).expect("done item must parse") {
            DatagramRead::Done => {}
            DatagramRead::Bytes(_) => panic!("a done item must map to DatagramRead::Done"),
        }
    }

    /// A `{ done: false, value: Uint8Array }` item yields the datagram bytes,
    /// copied out of the view in order.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn parse_read_result_uint8array_yields_bytes() {
        let bytes: Vec<u8> = vec![1, 2, 3, 4, 250, 0, 128];
        let view = Uint8Array::from(&bytes[..]);
        let result = worker_message(&[
            ("done", JsValue::from_bool(false)),
            ("value", view.into()),
        ]);

        match parse_read_result(&result).expect("a Uint8Array value must parse") {
            DatagramRead::Bytes(data) => assert_eq!(data, bytes),
            DatagramRead::Done => panic!("a value item must map to DatagramRead::Bytes"),
        }
    }

    /// A non-`Uint8Array` `value` is rejected with the typed
    /// `"Expected Uint8Array"` error (the branch that guards the receive loop
    /// against malformed stream items).
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    fn parse_read_result_non_uint8array_value_is_typed_error() {
        let result = worker_message(&[
            ("done", JsValue::from_bool(false)),
            ("value", JsValue::from_str("not an array")),
        ]);

        let err = parse_read_result(&result).expect_err("a non-Uint8Array value must error");
        assert_eq!(err.as_string().as_deref(), Some("Expected Uint8Array"));
    }

}
