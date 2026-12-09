//! A viewport on a 2x screen, from a real client: its destination is in
//! the output's units whatever its buffer's scale (rootful Xwayland at
//! scale 1, stretched over a Retina screen: run.sh's STEAM_SCREEN).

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
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface},
};
use wayland_protocols::{
    wp::viewporter::client::{wp_viewport, wp_viewporter},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[derive(Debug)]
enum Seen {
    Frame { id: u32, size: (i32, i32) },
    Layout(Vec<Layer>),
}

struct Recorder(mpsc::Sender<Seen>);

impl Host for Recorder {
    fn frame(&mut self, id: u32, _pixels: &[u8], data: &BufferData, _damage: &[Rect]) {
        let _ = self.0.send(Seen::Frame { id, size: (data.width, data.height) });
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
    configured: bool,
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

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Client: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore wp_viewporter::WpViewporter);
delegate_noop!(Client: ignore wp_viewport::WpViewport);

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

#[test]
fn viewport_on_a_2x_screen() {
    let dir = tempfile::tempdir().unwrap();
    // Only this test (its own process) touches XDG_RUNTIME_DIR.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir.path()) };
    let (tx, seen) = mpsc::channel();
    std::thread::spawn(move || {
        let options = Options { screen: (400, 300), scale: 2, ..Options::default() };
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

    // Rootful Xwayland -fullscreen without -hidpi: a 100x50 buffer at
    // scale 1, its viewport the whole screen in the output's units (200x150
    // on a 400x300 screen at 2x): all 400x300 of its pixels.
    let size = 100 * 50 * 4;
    let name = format!("/macwl-vp-{}", std::process::id());
    let fd = shm::open(&name, shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR).unwrap();
    shm::unlink(&name).unwrap();
    ftruncate(&fd, size as u64).unwrap();
    let pool = c.shm.as_ref().unwrap().create_pool(fd.as_fd(), size, &qh, ());
    let buffer = pool.create_buffer(0, 100, 50, 400, wl_shm::Format::Argb8888, &qh, ());
    let top = c.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg = c.wm_base.as_ref().unwrap().get_xdg_surface(&top, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    top.commit();
    while !c.configured {
        queue.blocking_dispatch(&mut c).unwrap();
    }
    let viewport = c.viewporter.as_ref().expect("no wp_viewporter").get_viewport(&top, &qh, ());
    viewport.set_destination(200, 150);
    top.attach(Some(&buffer), 0, 0);
    top.commit();
    queue.roundtrip(&mut c).unwrap();
    let mut id = 0;
    assert!(wait(&seen, |s| matches!(s, Seen::Frame { id: i, size: (100, 50) } if { id = *i; true })));
    let full = Layer { id, x: 0, y: 0, w: 400, h: 300, src: (0, 0, 100, 50) };
    assert!(wait(&seen, |s| matches!(s, Seen::Layout(l) if l == &[full])), "not stretched over the screen");
}
