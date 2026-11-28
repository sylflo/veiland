// SPDX-License-Identifier: GPL-3.0-or-later

//! Lifecycle primitives that collapse the boilerplate every plugin used to
//! copy-paste: the connect/handshake/hello preamble, the wait-for-first-
//! Configure loop, and the FrameDone/BufferReleased self-pacing state
//! machine.
//!
//! These are **primitives the author drives**, not a framework. The author
//! still owns `main()`, the render code, and the event loop — `FramePacer`
//! just hands back one of three outcomes per turn so the loop body stays a
//! few obvious lines instead of a subtle flag dance. (If a `run_plugin()`
//! framework is ever wanted, it would be a thin layer over these — see the
//! crate-level decision in CLAUDE.md / project memory.)
//!
//! Typical shape:
//!
//! ```ignore
//! let mut conn = Connection::connect(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))?;
//! let cfg = match conn.wait_for_configure()? {
//!     Some(c) => c,
//!     None => return Ok(()), // shutdown before first configure
//! };
//! let mut dma = DmaBuffer::new(&gbm_egl, cfg.region_w, cfg.region_h)?;
//! let mut pacer = FramePacer::self_paced();
//! loop {
//!     match pacer.next(&mut conn)? {
//!         Frame::Render => {
//!             // ... render into `dma`, then hand it off. `conn.submit_frame`
//!             // picks the sync model (fence fd vs glFinish) for you.
//!             conn.submit_frame(&dma, &gbm_egl)?;
//!             pacer.submitted();
//!         }
//!         Frame::Reconfigure(c) => {
//!             dma.resize_or_keep(&gbm_egl, c.region_w, c.region_h, PLUGIN_NAME);
//!         }
//!         Frame::Shutdown => return Ok(()),
//!     }
//! }
//! ```

use std::time::{Duration, Instant};

use veiland_protocol::{Buffer, Configure, ServerMessage};

use crate::buffer::DmaBuffer;
use crate::error::PluginError;
use crate::render::GbmEgl;
use crate::socket::Connection;
use crate::sync::SyncFence;

impl Connection {
    /// The full connect preamble in one call: read the socket fd from the
    /// environment, negotiate the protocol version + host capabilities, and
    /// send `Hello`. Equivalent to `from_env()` + `handshake()` +
    /// `send_hello(name, version)`, which every plugin did verbatim.
    ///
    /// `name` is the plugin's wire name (≤64 bytes), `version` its version
    /// string (≤32 bytes) — typically `env!("CARGO_PKG_VERSION")`.
    pub fn connect(name: &str, version: &str) -> Result<Self, PluginError> {
        let mut conn = Self::from_env()?;
        conn.handshake()?;
        conn.send_hello(name, version)?;
        Ok(conn)
    }

    /// Block until the host sends the first `Configure`, returning it.
    ///
    /// Returns `Ok(None)` if the host shuts down (or disconnects) before any
    /// Configure arrives — the caller should exit cleanly, not treat it as an
    /// error. Non-Configure messages that arrive before the first Configure
    /// (there generally are none in v1) are logged and skipped.
    ///
    /// The plugin needs the first Configure to learn its region size before
    /// it can allocate a dmabuf, so this is always the step right after
    /// `connect`.
    pub fn wait_for_configure(&mut self) -> Result<Option<Configure>, PluginError> {
        loop {
            match self.recv_event() {
                Ok(ServerMessage::Configure(c)) => return Ok(Some(c)),
                Ok(ServerMessage::Shutdown) => return Ok(None),
                Ok(other) => {
                    eprintln!(
                        "veiland-plugin: unexpected pre-configure message {other:?}, ignoring"
                    );
                }
                // A disconnect before the first Configure is a clean exit, not
                // a crash — same treatment as Shutdown.
                Err(PluginError::Disconnected) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
}

/// One turn of the plugin's main loop, as decided by [`FramePacer::next`].
#[derive(Debug)]
pub enum Frame {
    /// Render a new frame now and submit a buffer, then call
    /// [`FramePacer::submitted`]. A `Render` you don't submit comes straight
    /// back: the gates stay open until `submitted` closes them.
    Render,
    /// The host re-sent `Configure`: a resize, a scale change, or the 30 s
    /// time tick (same size, new time). Any buffer in flight has been
    /// released, so reallocating here is safe. An on-demand pacer redraws
    /// only if you call [`FramePacer::mark_dirty`] (e.g. when
    /// `resize_or_keep` returns `true`).
    Reconfigure(Configure),
    /// The host asked the plugin to exit (or disconnected). The caller should
    /// return from its loop cleanly.
    Shutdown,
}

/// Which cadence a [`FramePacer`] drives. The modes differ only in whether
/// a submitted frame re-arms the dirty gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Animated plugins (particles, sakura): every frame the host grants is
    /// rendered, so the compositor's repaint rate drives the animation.
    SelfPaced,
    /// Mostly-static plugins (wallpaper, vignette): the first frame, then
    /// only after [`FramePacer::mark_dirty`]. Idle in between.
    OnDemand,
}

/// The FrameDone/BufferReleased pacing state machine the plugins share. A
/// frame renders only when three gates are open (the same model as the
/// Python SDK's pacer):
///
/// - **released**: the host released the buffer we last sent (or none is in
///   flight). Never draw into a buffer the host may still sample.
/// - **cue**: the host sent `FrameDone` since our last submit (it may land
///   before or after the matching `BufferReleased`).
/// - **dirty**: the content wants a repaint. Always re-armed for
///   self-paced; set by [`mark_dirty`](Self::mark_dirty) for on-demand.
///
/// ```ignore
/// let mut pacer = FramePacer::on_demand(); // or ::self_paced()
/// loop {
///     match pacer.next(&mut conn)? {
///         Frame::Render => { /* draw + submit */ pacer.submitted(); }
///         Frame::Reconfigure(c) => {
///             if dma.resize_or_keep(&gbm_egl, c.region_w, c.region_h, NAME) {
///                 pacer.mark_dirty();
///             }
///         }
///         Frame::Shutdown => break,
///     }
/// }
/// ```
pub struct FramePacer {
    mode: Mode,
    released: bool,
    have_cue: bool,
    dirty: bool,
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::self_paced()
    }
}

impl FramePacer {
    /// Continuous-redraw pacing for animated plugins: renders every frame the
    /// host grants, so the loop runs at the compositor's repaint rate.
    pub fn self_paced() -> Self {
        Self::new(Mode::SelfPaced)
    }

    /// Event-driven pacing for mostly-static plugins: renders the first
    /// frame, then only after [`mark_dirty`](Self::mark_dirty). In between
    /// the plugin sends nothing and the host keeps showing its last buffer.
    /// Use [`next_timeout`](Self::next_timeout) for a timed refresh.
    pub fn on_demand() -> Self {
        Self::new(Mode::OnDemand)
    }

    fn new(mode: Mode) -> Self {
        // Nothing in flight, no cue yet, and the first frame always draws.
        Self {
            mode,
            released: true,
            have_cue: false,
            dirty: true,
        }
    }

    /// Request a repaint on the next frame the host grants. On-demand plugins
    /// call this when what they draw changed; a no-op for self-paced.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Block for the next actionable outcome: [`next_timeout`](Self::next_timeout)
    /// with no timeout.
    pub fn next(&mut self, conn: &mut Connection) -> Result<Frame, PluginError> {
        loop {
            if let Some(frame) = self.next_timeout(conn, None)? {
                return Ok(frame);
            }
        }
    }

    /// Like [`next`](Self::next), but returns `Ok(None)` once `timeout` has
    /// passed, so a plugin can refresh on a timer (re-read its data, then
    /// [`mark_dirty`](Self::mark_dirty) if it changed). `None` waits forever.
    /// The timeout bounds the whole call, not each host message.
    ///
    /// `FrameDone` and `BufferReleased` are absorbed. Returns:
    /// - [`Frame::Render`] when all three gates are open; the caller MUST
    ///   call [`submitted`](Self::submitted) after sending the buffer.
    /// - [`Frame::Reconfigure`] on a mid-stream Configure, after draining
    ///   the in-flight buffer's release.
    /// - [`Frame::Shutdown`] on Shutdown or a clean disconnect.
    pub fn next_timeout(
        &mut self,
        conn: &mut Connection,
        timeout: Option<Duration>,
    ) -> Result<Option<Frame>, PluginError> {
        // An overflowing deadline just means "wait forever".
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        loop {
            // Check before blocking: a mark_dirty() since the last call can
            // render straight away on a cue and release already banked.
            if self.released && self.have_cue && self.dirty {
                return Ok(Some(Frame::Render));
            }
            if let Some(deadline) = deadline
                && !conn.wait_readable(deadline)?
            {
                return Ok(None);
            }
            match recv_or_eof(conn)? {
                Some(ServerMessage::FrameDone) => self.have_cue = true,
                Some(ServerMessage::BufferReleased(_)) => self.released = true,
                Some(ServerMessage::Configure(c)) => {
                    return self.drain_for_reconfigure(conn, c).map(Some);
                }
                Some(ServerMessage::Shutdown) | None => return Ok(Some(Frame::Shutdown)),
            }
        }
    }

    /// Tell the pacer a buffer was just submitted: it is in flight, the cue
    /// is spent, and the content is clean (self-paced re-arms dirty at once).
    /// Call this immediately after `conn.submit_frame(...)`.
    pub fn submitted(&mut self) {
        self.released = false;
        self.have_cue = false;
        self.dirty = self.mode == Mode::SelfPaced;
    }

    /// A Configure arrived: wait out the in-flight buffer's release first, so
    /// the caller can reallocate safely. Keeps a FrameDone seen meanwhile,
    /// honours Shutdown, and lets a newer Configure supersede.
    fn drain_for_reconfigure(
        &mut self,
        conn: &mut Connection,
        cfg: Configure,
    ) -> Result<Frame, PluginError> {
        let mut latest = cfg;
        while !self.released {
            match recv_or_eof(conn)? {
                Some(ServerMessage::BufferReleased(_)) => self.released = true,
                Some(ServerMessage::FrameDone) => self.have_cue = true,
                Some(ServerMessage::Configure(c)) => latest = c,
                Some(ServerMessage::Shutdown) | None => return Ok(Frame::Shutdown),
            }
        }
        Ok(Frame::Reconfigure(latest))
    }
}

/// `recv_event` with a clean host disconnect mapped to `None`.
fn recv_or_eof(conn: &mut Connection) -> Result<Option<ServerMessage>, PluginError> {
    match conn.recv_event() {
        Ok(msg) => Ok(Some(msg)),
        Err(PluginError::Disconnected) => Ok(None),
        Err(e) => Err(e),
    }
}

impl Connection {
    /// Submit the current dmabuf frame to the host.
    ///
    /// Builds the wire `Buffer` message from `dma` fresh every call (id = 0).
    /// Picks sync model from the two cached capability booleans: fast path =
    /// `glFlush` + fence fd; slow path = `glFinish`. Replaces the
    /// `buffer_msg_for` + `fast_path` plumbing every plugin previously
    /// copy-pasted.
    pub fn submit_frame(&mut self, dma: &DmaBuffer, gbm_egl: &GbmEgl) -> Result<(), PluginError> {
        let buf_msg = Buffer {
            id: 0,
            width: dma.width(),
            height: dma.height(),
            format: dma.format(),
            modifier: dma.modifier(),
            stride: dma.stride(),
            offset: 0,
        };
        if self.host_supports_fence_fd() && gbm_egl.supports_fence_fd() {
            // SAFETY: requires a current GL context, which all plugins have
            // after GbmEgl::new(). glFlush flushes without blocking so the
            // fence fd signals when the GPU actually finishes.
            unsafe { gl::Flush() };
            let fence = SyncFence::create(gbm_egl)?;
            self.send_buffer(&buf_msg, dma.dmabuf_fd(), Some(fence.as_fd()))
        } else {
            dma.finish();
            self.send_buffer(&buf_msg, dma.dmabuf_fd(), None)
        }
    }
}
