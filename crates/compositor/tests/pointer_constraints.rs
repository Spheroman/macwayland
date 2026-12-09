//! Pointer constraints, from a real client: a lock holds the pointer still
//! (only the mouse's motion goes on) and ends, the host told, when its
//! surface goes or its client does, without waiting for the mouse to move;
//! a confinement keeps the pointer in its region, which it activates in.

use std::{
    os::fd::{AsFd, AsRawFd},
    sync::mpsc,
    time::{Duration, Instant},
};

use macwl_compositor::{BufferData, Host, InputEvent, Layer, Options, Rect};
use rustix::{
    fs::{Mode, ftruncate},
    shm,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::{
    wp::{
        pointer_constraints::zv1::client::{zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1},
        relative_pointer::zv1::client::{zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[derive(Debug)]
enum Seen {
    Layout(Vec<Layer>),
    Lock(bool),
}

struct Recorder(mpsc::Sender<Seen>);

impl Host for Recorder {
    fn frame(&mut self, _: u32, _: &[u8], _: &BufferData, _: &[Rect]) {}
    fn layout(&mut self, layers: &[Layer]) {
        let _ = self.0.send(Seen::Layout(layers.to_vec()));
    }
    fn pointer_lock(&mut self, locked: bool) {
        let _ = self.0.send(Seen::Lock(locked));
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Enter(f64, f64),
    Leave,
    Motion(f64, f64),
    Relative(f64, f64),
    Locked,
    Unlocked,
    Confined,
    Unconfined,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    relative: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    configured: bool,
    events: Vec<Event>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(c: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            match interface.as_str() {
                "wl_compositor" => c.compositor = Some(registry.bind(name, 4, qh, ())),
                "wl_shm" => c.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => c.wm_base = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => c.seat = Some(registry.bind(name, 5, qh, ())),
                "zwp_pointer_constraints_v1" => c.constraints = Some(registry.bind(name, 1, qh, ())),
                "zwp_relative_pointer_manager_v1" => c.relative = Some(registry.bind(name, 1, qh, ())),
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

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(c: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { surface_x, surface_y, .. } => c.events.push(Event::Enter(surface_x, surface_y)),
            wl_pointer::Event::Leave { .. } => c.events.push(Event::Leave),
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => c.events.push(Event::Motion(surface_x, surface_y)),
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for Client {
    fn event(c: &mut Self, _: &zwp_relative_pointer_v1::ZwpRelativePointerV1, event: zwp_relative_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
            c.events.push(Event::Relative(dx, dy));
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for Client {
    fn event(c: &mut Self, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, event: zwp_locked_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => c.events.push(Event::Locked),
            zwp_locked_pointer_v1::Event::Unlocked => c.events.push(Event::Unlocked),
            _ => {}
        }
    }
}

impl Dispatch<zwp_confined_pointer_v1::ZwpConfinedPointerV1, ()> for Client {
    fn event(c: &mut Self, _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, event: zwp_confined_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => c.events.push(Event::Confined),
            zwp_confined_pointer_v1::Event::Unconfined => c.events.push(Event::Unconfined),
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_region::WlRegion);
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(Client: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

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

/// The client's events, until it has seen `event` (or two seconds pass).
fn until(queue: &mut EventQueue<Client>, c: &mut Client, event: Event) -> bool {
    until_with(queue, c, |c| c.events.contains(&event))
}

fn until_with(queue: &mut EventQueue<Client>, c: &mut Client, done: impl Fn(&Client) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        queue.roundtrip(c).unwrap();
        if done(c) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// The pointer's positions the client was told of.
fn motions(c: &Client) -> Vec<(f64, f64)> {
    c.events.iter().filter_map(|e| if let Event::Motion(x, y) = e { Some((*x, *y)) } else { None }).collect()
}

/// The client's events for a moment: what comes without being waited for.
fn settle(queue: &mut EventQueue<Client>, c: &mut Client) {
    for _ in 0..10 {
        queue.roundtrip(c).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn pointer_constraints() {
    let dir = tempfile::tempdir().unwrap();
    // Only this test touches XDG_RUNTIME_DIR, which the compositor reads.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir.path()) };
    let (tx, seen) = mpsc::channel();
    let (input, events) = macwl_compositor::input_channel();
    std::thread::spawn(move || {
        let options = Options { screen: (400, 300), input: Some(events), ..Options::default() };
        let _ = macwl_compositor::run_with(Box::new(Recorder(tx)), options);
    });
    while !dir.path().join("wayland-mac").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { std::env::set_var("WAYLAND_DISPLAY", "wayland-mac") };
    let move_to = |x: f64, y: f64, dx: f64| input.send(InputEvent::PointerMotion { x, y, dx, dy: 0.0, time_ms: 0 }).unwrap();

    let conn = Connection::connect_to_env().unwrap();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut c = Client::default();
    queue.roundtrip(&mut c).unwrap();
    let pointer = c.seat.as_ref().unwrap().get_pointer(&qh, ());
    c.relative.as_ref().expect("no relative pointer").get_relative_pointer(&pointer, &qh, ());
    let constraints = c.constraints.clone().expect("no pointer constraints");

    // A 200x100 window, centred on the 400x300 screen: at (100, 100).
    let size = 200 * 100 * 4;
    let name = format!("/macwl-constraints-{}", std::process::id());
    let fd = shm::open(&name, shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR, Mode::RUSR | Mode::WUSR).unwrap();
    shm::unlink(&name).unwrap();
    ftruncate(&fd, size as u64).unwrap();
    let pool = c.shm.as_ref().unwrap().create_pool(fd.as_fd(), size, &qh, ());
    let buffer = pool.create_buffer(0, 200, 100, 800, wl_shm::Format::Argb8888, &qh, ());
    let surface = c.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg = c.wm_base.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    surface.commit();
    while !c.configured {
        queue.blocking_dispatch(&mut c).unwrap();
    }
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(&mut c).unwrap();
    assert!(wait(&seen, |s| matches!(s, Seen::Layout(l) if l.len() == 1)));

    // Locked over the window: the host holds its cursor, and only the
    // mouse's motion reaches the client.
    move_to(150.0, 150.0, 0.0);
    assert!(until(&mut queue, &mut c, Event::Enter(50.0, 50.0)));
    let lock = constraints.lock_pointer(&surface, &pointer, None, zwp_pointer_constraints_v1::Lifetime::Persistent, &qh, ());
    assert!(until(&mut queue, &mut c, Event::Locked));
    assert!(wait(&seen, |s| matches!(s, Seen::Lock(true))));
    c.events.clear();
    move_to(300.0, 250.0, 7.0);
    assert!(until(&mut queue, &mut c, Event::Relative(7.0, 0.0)));
    assert!(!c.events.iter().any(|e| matches!(e, Event::Motion(..))), "moved while locked: {:?}", c.events);

    // The window unmapped: the lock ends with no more motion, the host
    // lets its cursor go.
    surface.attach(None, 0, 0);
    surface.commit();
    assert!(until(&mut queue, &mut c, Event::Unlocked));
    assert!(c.events.contains(&Event::Leave));
    assert!(wait(&seen, |s| matches!(s, Seen::Lock(false))));
    lock.destroy();

    // Confined to a region (10, 10, 40x20): not active while the pointer is
    // outside it, then active, and the pointer kept in it.
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(&mut c).unwrap();
    c.events.clear();
    move_to(105.0, 105.0, 0.0);
    assert!(until(&mut queue, &mut c, Event::Enter(5.0, 5.0)));
    let region = c.compositor.as_ref().unwrap().create_region(&qh, ());
    region.add(10, 10, 40, 20);
    let confine = constraints.confine_pointer(&surface, &pointer, Some(&region), zwp_pointer_constraints_v1::Lifetime::Persistent, &qh, ());
    settle(&mut queue, &mut c);
    assert!(!c.events.contains(&Event::Confined), "confined outside its region");
    move_to(120.0, 115.0, 0.0);
    assert!(until(&mut queue, &mut c, Event::Motion(20.0, 15.0)));
    move_to(121.0, 115.0, 0.0);
    assert!(until(&mut queue, &mut c, Event::Confined));
    c.events.clear();
    move_to(390.0, 290.0, 0.0);
    move_to(10.0, 290.0, 0.0);
    assert!(until_with(&mut queue, &mut c, |c| motions(c).len() == 2), "{:?}", c.events);
    let motions = motions(&c);
    for &(x, y) in &motions {
        assert!((10.0..50.0).contains(&x) && (10.0..30.0).contains(&y), "out of the region: {x}, {y}");
    }
    assert!(motions[0].0 > 49.9 && motions[0].1 > 29.9 && motions[1].0 == 10.0, "not the nearest points: {motions:?}");
    assert!(!c.events.contains(&Event::Leave), "left while confined");
    confine.destroy();

    // Locked again, then the client gone: the host lets its cursor go.
    queue.roundtrip(&mut c).unwrap();
    let _lock = constraints.lock_pointer(&surface, &pointer, None, zwp_pointer_constraints_v1::Lifetime::Persistent, &qh, ());
    assert!(until(&mut queue, &mut c, Event::Locked));
    assert!(wait(&seen, |s| matches!(s, Seen::Lock(true))));
    unsafe { libc::shutdown(conn.backend().poll_fd().as_raw_fd(), libc::SHUT_RDWR) };
    assert!(wait(&seen, |s| matches!(s, Seen::Lock(false))), "still locked after the client went");
}
