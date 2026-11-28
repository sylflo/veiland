// SPDX-License-Identifier: GPL-3.0-or-later

//! `FramePacer` against a fake host that answers like veiland-core: a
//! `FrameDone` for every Buffer, a `BufferReleased` after each repaint. The
//! plugin side never sends real buffers; `submitted()` stands in for one.

use std::io::IoSlice;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockType, sendmsg, socketpair};
use veiland_plugin::{Connection, Frame, FramePacer};
use veiland_protocol::{BufferReleased, Configure, ServerMessage};

const SHORT: Duration = Duration::from_millis(50);

fn pair() -> (OwnedFd, Connection) {
    let (host, plugin) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::empty(),
    )
    .expect("socketpair");
    (host, Connection::from_fd(plugin))
}

fn send(host: &OwnedFd, msg: &ServerMessage) {
    let mut buf = Vec::new();
    msg.encode(&mut buf);
    sendmsg::<()>(
        host.as_raw_fd(),
        &[IoSlice::new(&buf)],
        &[],
        MsgFlags::empty(),
        None,
    )
    .expect("host sendmsg");
}

fn frame_done(host: &OwnedFd) {
    send(host, &ServerMessage::FrameDone);
}

fn released(host: &OwnedFd) {
    send(
        host,
        &ServerMessage::BufferReleased(BufferReleased { id: 0 }),
    );
}

fn configure(w: u32, h: u32) -> ServerMessage {
    ServerMessage::Configure(Configure {
        region_x: 0,
        region_y: 0,
        region_w: w,
        region_h: h,
        scale_120: 120,
        time_unix_seconds: 1_700_000_000,
        time_tz_offset_seconds: 0,
        output_name: "eDP-1".to_string(),
    })
}

/// Queue the spawn-time cue plus `cycles` host repaints, then Shutdown,
/// and count how many frames the pacer renders.
fn count_renders(mut pacer: FramePacer, cycles: usize) -> usize {
    let (host, mut conn) = pair();
    frame_done(&host); // spawn-time cue
    for _ in 0..cycles {
        frame_done(&host); // core: Buffer received
        released(&host); // core: repainted
    }
    send(&host, &ServerMessage::Shutdown);
    let mut renders = 0;
    loop {
        match pacer.next(&mut conn).expect("next") {
            Frame::Render => {
                renders += 1;
                pacer.submitted();
            }
            Frame::Reconfigure(_) => {}
            Frame::Shutdown => return renders,
        }
    }
}

#[test]
fn self_paced_renders_every_host_cycle() {
    assert_eq!(count_renders(FramePacer::self_paced(), 5), 6);
}

#[test]
fn on_demand_does_not_redraw_on_host_cycles() {
    // The bug: today this is 6, same as self_paced.
    assert_eq!(count_renders(FramePacer::on_demand(), 5), 1);
}

/// Take the first frame (spawn-time FrameDone) and mark it submitted.
fn first_frame(host: &OwnedFd, conn: &mut Connection, pacer: &mut FramePacer) {
    frame_done(host);
    let f = pacer.next(conn).expect("next");
    assert!(matches!(f, Frame::Render), "first frame: got {f:?}");
    pacer.submitted();
}

#[test]
fn on_demand_idles_after_first_frame() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    frame_done(&host);
    released(&host);
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(f.is_none(), "expected idle, got {f:?}");
}

#[test]
fn mark_dirty_renders_at_once_when_idle() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    frame_done(&host);
    released(&host);
    assert!(
        pacer
            .next_timeout(&mut conn, Some(SHORT))
            .expect("next")
            .is_none()
    );
    // Cue and release are banked: no new host message is needed.
    pacer.mark_dirty();
    let f = pacer
        .next_timeout(&mut conn, Some(Duration::ZERO))
        .expect("next");
    assert!(matches!(f, Some(Frame::Render)), "got {f:?}");
}

#[test]
fn mark_dirty_waits_for_the_release() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    pacer.mark_dirty();
    frame_done(&host);
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(f.is_none(), "rendered into an unreleased buffer: {f:?}");
    released(&host);
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(matches!(f, Some(Frame::Render)), "got {f:?}");
}

#[test]
fn reconfigure_drains_in_flight_buffer_and_coalesces() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    send(&host, &configure(100, 100));
    frame_done(&host);
    send(&host, &configure(200, 200));
    released(&host);
    match pacer.next(&mut conn).expect("next") {
        Frame::Reconfigure(c) => assert_eq!((c.region_w, c.region_h), (200, 200)),
        other => panic!("expected Reconfigure, got {other:?}"),
    }
    // The drain banked the release and the cue: a resize redraw is immediate.
    pacer.mark_dirty();
    let f = pacer
        .next_timeout(&mut conn, Some(Duration::ZERO))
        .expect("next");
    assert!(matches!(f, Some(Frame::Render)), "got {f:?}");
}

#[test]
fn time_tick_configure_does_not_redraw() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    frame_done(&host);
    released(&host);
    send(&host, &configure(100, 100));
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(matches!(f, Some(Frame::Reconfigure(_))), "got {f:?}");
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(f.is_none(), "expected idle, got {f:?}");
}

#[test]
fn shutdown_during_drain() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    first_frame(&host, &mut conn, &mut pacer);
    send(&host, &configure(100, 100));
    send(&host, &ServerMessage::Shutdown);
    let f = pacer.next(&mut conn).expect("next");
    assert!(matches!(f, Frame::Shutdown), "got {f:?}");
}

#[test]
fn host_eof_is_shutdown() {
    let (host, mut conn) = pair();
    let mut pacer = FramePacer::on_demand();
    drop(host);
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(matches!(f, Some(Frame::Shutdown)), "got {f:?}");
}

#[test]
fn next_timeout_times_out() {
    let (_host, mut conn) = pair(); // keep the host end open
    let mut pacer = FramePacer::on_demand();
    let start = Instant::now();
    let f = pacer.next_timeout(&mut conn, Some(SHORT)).expect("next");
    assert!(f.is_none(), "got {f:?}");
    assert!(start.elapsed() >= Duration::from_millis(40));
}
