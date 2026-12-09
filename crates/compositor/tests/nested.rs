//! A nested compositor's output, as KWin's Wayland backend makes it
//! (scripts/kde/run.sh): a window whose own buffer is a single black pixel
//! stretched over the screen by its viewport, what it draws in a subsurface
//! on that, and its frames paced by presentation feedback, timed on the
//! guests' CLOCK_MONOTONIC (the host's CLOCK_UPTIME_RAW).

use std::{
    os::fd::AsFd,
    sync::mpsc,
    time::{Duration, Instant},
};

use macwl_compositor::{BufferData, Host, Layer, Options, Rect};
use rustix::{
    fs::{Mode, ftruncate},
    shm,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::{
    wp::{
        presentation_time::client::{wp_presentation, wp_presentation_feedback},
        single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1,
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[derive(Debug)]
enum Seen {
    Frame { id: u32, size: (i32, i32), first: [u8; 4] },
    Layout(Vec<Layer>),
}

struct Recorder(mpsc::Sender<Seen>);

impl Host for Recorder {
    fn frame(&mut self, id: u32, pixels: &[u8], data: &BufferData, _damage: &[Rect]) {
        let at = data.offset as usize;
        let first = pixels[at..at + 4].try_into().unwrap();
        let _ = self.0.send(Seen::Frame { id, size: (data.width, data.height), first });
    }
    fn layout(&mut self, layers: &[Layer]) {
        let _ = self.0.send(Seen::Layout(layers.to_vec()));
    }
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    single_pixel: Option<wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1>,
    presentation: Option<wp_presentation::WpPresentation>,
    clock: Option<u32>,
    configured: bool,
    /// Presented: (seconds, nanoseconds, refresh in ns).
    presented: Option<(u64, u32, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, 4, qh, ())),
                "wl_subcompositor" => c.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.wm_base = Some(registry.bind(name, 1, qh, ())),
                "wp_viewporter" => c.viewporter = Some(registry.bind(name, 1, qh, ())),
                "wp_single_pixel_buffer_manager_v1" => c.single_pixel = Some(registry.bind(name, 1, qh, ())),
                "wp_presentation" => c.presentation = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(c: &mut Self, surface: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            c.configured = true;
        }
    }
}

impl Dispatch<wp_presentation::WpPresentation, ()> for Client {
    fn event(c: &mut Self, _: &wp_presentation::WpPresentation, event: wp_presentation::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            c.clock = Some(clk_id);
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, ()> for Client {
    fn event(
        c: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, refresh, .. } = event {
            c.presented = Some((((tv_sec_hi as u64) << 32) | tv_sec_lo as u64, tv_nsec, refresh));
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_output::WlOutput);
delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore wp_viewporter::WpViewporter);
delegate_noop!(Client: ignore wp_viewport::WpViewport);
delegate_noop!(Client: ignore wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1);

/// What the host saw, until `done` says so (or two seconds pass).
fn wait(seen: &mpsc::Receiver<Seen>, mut done: impl FnMut(&Seen) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(2);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match seen.recv_timeout(left) {
            Ok(s) if done(&s) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// The host's CLOCK_UPTIME_RAW, in ns.
fn uptime_ns() -> u128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut ts) };
    ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
}

#[test]
fn a_nested_compositors_output() {
    let dir = tempfile::tempdir().unwrap();
    // Only this test (its own process) touches XDG_RUNTIME_DIR.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir.path()) };
    let (tx, seen) = mpsc::channel();
    std::thread::spawn(move || {
        let options = Options { screen: (400, 300), scale: 2, refresh_mhz: 120_000, ..Options::default() };
        let _ = macwl_compositor::run_with(Box::new(Recorder(tx)), options);
    });
    let socket = dir.path().join("wayland-mac");
    while !socket.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { std::env::set_var("WAYLAND_DISPLAY", "wayland-mac") };

    let conn = Connection::connect_to_env().unwrap();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut c = Client::default();
    queue.roundtrip(&mut c).unwrap();
    queue.roundtrip(&mut c).unwrap();
    // Linux's CLOCK_MONOTONIC.
    assert_eq!(c.clock, Some(1), "presentation clock");

    let top = c.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg = c.wm_base.as_ref().unwrap().get_xdg_surface(&top, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    top.commit();
    while !c.configured {
        queue.blocking_dispatch(&mut c).unwrap();
    }

    // What it draws: a 40x20 buffer in a subsurface.
    let size = 40 * 20 * 4;
    let name = format!("/macwl-nested-{}", std::process::id());
    let fd = shm::open(&name, shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR).unwrap();
    shm::unlink(&name).unwrap();
    ftruncate(&fd, size as u64).unwrap();
    let pool = c.shm.as_ref().unwrap().create_pool(fd.as_fd(), size, &qh, ());
    let drawn = pool.create_buffer(0, 40, 20, 160, wl_shm::Format::Argb8888, &qh, ());
    let layer = c.compositor.as_ref().unwrap().create_surface(&qh, ());
    let sub = c.subcompositor.as_ref().unwrap().get_subsurface(&layer, &top, &qh, ());
    sub.set_position(10, 5);
    layer.attach(Some(&drawn), 0, 0);
    layer.commit();

    // The window: black, stretched over the screen (200x150 points).
    let black = c.single_pixel.as_ref().expect("no wp_single_pixel_buffer_manager_v1").create_u32_rgba_buffer(0, 0, 0, u32::MAX, &qh, ());
    let viewport = c.viewporter.as_ref().unwrap().get_viewport(&top, &qh, ());
    viewport.set_destination(200, 150);
    top.attach(Some(&black), 0, 0);
    let before = uptime_ns();
    let _feedback = c.presentation.as_ref().expect("no wp_presentation").feedback(&top, &qh, ());
    top.commit();
    queue.roundtrip(&mut c).unwrap();

    let (mut window, mut drawn_id) = (0, 0);
    assert!(wait(&seen, |s| matches!(s, Seen::Frame { id, size: (1, 1), first: [0, 0, 0, 255] } if { window = *id; true })), "no black pixel");
    assert!(wait(&seen, |s| matches!(s, Seen::Frame { id, size: (40, 20), .. } if { drawn_id = *id; true })));
    let expected = [
        Layer { id: window, x: 0, y: 0, w: 400, h: 300, src: (0, 0, 1, 1) },
        Layer { id: drawn_id, x: 20, y: 10, w: 40, h: 20, src: (0, 0, 40, 20) },
    ];
    assert!(wait(&seen, |s| matches!(s, Seen::Layout(l) if l == &expected)), "not the pixel stretched, the drawing on it");

    // Presented at the next refresh, on the guests' clock, at 120 Hz.
    let end = Instant::now() + Duration::from_secs(2);
    while c.presented.is_none() && Instant::now() < end {
        queue.roundtrip(&mut c).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let (sec, nsec, refresh) = c.presented.expect("never presented");
    let at = sec as u128 * 1_000_000_000 + nsec as u128;
    assert!(at >= before && at <= uptime_ns(), "presented at {at}, not between {before} and now");
    assert_eq!(refresh, 8_333_333);
}
