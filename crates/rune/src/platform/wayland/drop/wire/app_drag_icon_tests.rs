//! Deterministic mock-Wayland wire tests for `app_drag` compositor drag-icon surfaces (#14150).

use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune_wayland::globals::{GlobalList, GlobalListContents, registry_queue_init};
use rune_wayland::protocol::wl_buffer;
use rune_wayland::protocol::wl_compositor::{self, WlCompositor};
use rune_wayland::protocol::wl_data_device;
use rune_wayland::protocol::wl_data_device_manager;
use rune_wayland::protocol::wl_data_offer;
use rune_wayland::protocol::wl_data_source;
use rune_wayland::protocol::wl_registry::{self, WlRegistry};
use rune_wayland::protocol::wl_seat;
use rune_wayland::protocol::wl_shm;
use rune_wayland::protocol::wl_shm_pool;
use rune_wayland::protocol::wl_surface::{self, WlSurface};
use rune_wayland::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use super::super::super::app_drag::APP_DRAG_ACTIONS;
use super::super::super::machine::DND_ACTION_MOVE;
use super::super::super::watch::destroy_globals;
use super::super::{mark_display_dead, shutdown};
use super::{
    active_app_drag_mime_for_display, begin_app_drag_with_icon_for_display,
    install_for_display_surface, pump_display, sync_app_drag_for_display,
};
use crate::app_drag::{alloc_drag_id, reset_global_for_test};
use crate::platform::wayland::drag_source::icon::PreparedIcon;
use crate::platform::wayland::serial::wire as serial_wire;
use crate::platform::wayland::wire_test_support::{
    push_str, push_u32, send_done, send_msg, u32_at,
};

const SERVER_OFFER_BASE: u32 = 0xff00_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Req {
    CreatePool { id: u32, size: i32 },
    CreateBuffer { pool: u32, id: u32, offset: i32, width: i32, height: i32 },
    DestroyBuffer(u32),
    DestroyPool(u32),
    StartDrag { source: u32, origin: u32, icon: u32, serial: u32 },
    SourceDestroy(u32),
    SurfaceAttach { surface: u32, buffer: u32, x: i32, y: i32 },
    SurfaceOffset { surface: u32, x: i32, y: i32 },
    SurfaceCommit(u32),
    SurfaceDestroy(u32),
}

fn i32_at(buf: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn wl_fixed(v: f32) -> u32 {
    ((f64::from(v) * 256.0).round() as i32) as u32
}

fn sample_icon(offset: (i32, i32)) -> PreparedIcon {
    PreparedIcon {
        width: 8,
        height: 4,
        argb8888: vec![0xff; 8 * 4 * 4],
        buffer_scale: 1,
        logical_size: (8, 4),
        viewport_size: None,
        offset,
    }
}

struct HostState;

impl Dispatch<WlRegistry, GlobalListContents> for HostState {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<WlCompositor, ()> for HostState {
    fn event(_: &mut Self, _: &WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<WlSurface, ()> for HostState {
    fn event(_: &mut Self, _: &WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

struct CleanupGuard;
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        shutdown();
        reset_global_for_test();
    }
}

struct Mock {
    _serial_guard: Option<serial_wire::SerialGuard>,
    _cleanup: CleanupGuard,
    surface_unreg: Option<WlSurface>,
    surface_a: Option<WlSurface>,
    compositor: Option<WlCompositor>,
    host_globals: Option<GlobalList>,
    host_queue: Option<EventQueue<HostState>>,
    host: Option<Connection>,
    surface_a_id: u32,
    surface_unreg_id: u32,
    display_ptr: usize,
    server_write: Option<Arc<Mutex<UnixStream>>>,
    device_id: Arc<AtomicU32>,
    next_offer: u32,
    reqs: Arc<Mutex<Vec<Req>>>,
    server_thread: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl Mock {
    fn start(compositor_version: u32, with_shm: bool) -> std::io::Result<Option<Self>> {
        shutdown();
        reset_global_for_test();
        let (client, mut server_read) = UnixStream::pair()?;
        server_read.set_read_timeout(Some(Duration::from_secs(10)))?;
        let server_write = Arc::new(Mutex::new(server_read.try_clone()?));
        let server_write_srv = Arc::clone(&server_write);
        let device_id = Arc::new(AtomicU32::new(0));
        let dev_srv = Arc::clone(&device_id);
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let reqs_srv = Arc::clone(&reqs);

        let server_thread = std::thread::spawn(move || -> std::io::Result<()> {
            let mut registries = HashSet::<u32>::new();
            let mut managers = HashSet::<u32>::new();
            let mut devices = HashSet::<u32>::new();
            let mut sources = HashSet::<u32>::new();
            let mut compositors = HashSet::<u32>::new();
            let mut surfaces = HashSet::<u32>::new();
            let mut shms = HashSet::<u32>::new();
            let mut pools = HashSet::<u32>::new();
            let mut buffers = HashSet::<u32>::new();
            let mut header = [0u8; 8];
            let record = |r: Req| reqs_srv.lock().unwrap().push(r);
            loop {
                match server_read.read_exact(&mut header) {
                    Ok(()) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::UnexpectedEof
                                | ErrorKind::ConnectionReset
                                | ErrorKind::BrokenPipe
                        ) =>
                    {
                        break;
                    }
                    Err(err) => return Err(err),
                }
                let sender = u32_at(&header, 0);
                let w1 = u32_at(&header, 4);
                let (size, opcode) = ((w1 >> 16) as usize, (w1 & 0xffff) as u16);
                if size < 8 {
                    break;
                }
                let mut payload = vec![0u8; size - 8];
                server_read.read_exact(&mut payload)?;

                if sender == 1 && opcode == 1 && payload.len() >= 4 {
                    let reg = u32_at(&payload, 0);
                    registries.insert(reg);
                    let mut globals = vec![
                        (1u32, "wl_seat", 5u32),
                        (2u32, "wl_data_device_manager", 3u32),
                        (3u32, "wl_compositor", compositor_version),
                    ];
                    if with_shm {
                        globals.push((4u32, "wl_shm", 1u32));
                    }
                    let mut tx = server_write_srv.lock().unwrap();
                    for (name, iface, ver) in globals {
                        let mut p = Vec::new();
                        push_u32(&mut p, name);
                        push_str(&mut p, iface);
                        push_u32(&mut p, ver);
                        send_msg(&mut tx, reg, wl_registry::EVT_GLOBAL_OPCODE, &p)?;
                    }
                } else if sender == 1 && opcode == 0 && payload.len() >= 4 {
                    let mut tx = server_write_srv.lock().unwrap();
                    send_done(&mut tx, u32_at(&payload, 0), 0)?;
                } else if registries.contains(&sender)
                    && opcode == wl_registry::REQ_BIND_OPCODE
                    && payload.len() >= 8
                {
                    let name = u32_at(&payload, 0);
                    let str_padded = (u32_at(&payload, 4) as usize + 3) & !3;
                    let off = 8 + str_padded + 4;
                    if payload.len() >= off + 4 {
                        let id = u32_at(&payload, off);
                        match name {
                            1 => {
                                let mut tx = server_write_srv.lock().unwrap();
                                send_msg(&mut tx, id, wl_seat::EVT_CAPABILITIES_OPCODE, &1u32.to_ne_bytes())?;
                            }
                            2 => { managers.insert(id); }
                            3 => { compositors.insert(id); }
                            4 => { shms.insert(id); }
                            _ => {}
                        }
                    }
                } else if managers.contains(&sender) {
                    if opcode == wl_data_device_manager::REQ_CREATE_DATA_SOURCE_OPCODE
                        && payload.len() >= 4
                    {
                        sources.insert(u32_at(&payload, 0));
                    } else if opcode == wl_data_device_manager::REQ_GET_DATA_DEVICE_OPCODE
                        && payload.len() >= 8
                    {
                        let id = u32_at(&payload, 0);
                        devices.insert(id);
                        dev_srv.store(id, Ordering::Release);
                    }
                } else if devices.contains(&sender)
                    && opcode == wl_data_device::REQ_START_DRAG_OPCODE
                    && payload.len() >= 16
                {
                    record(Req::StartDrag {
                        source: u32_at(&payload, 0),
                        origin: u32_at(&payload, 4),
                        icon: u32_at(&payload, 8),
                        serial: u32_at(&payload, 12),
                    });
                } else if sources.contains(&sender) && opcode == wl_data_source::REQ_DESTROY_OPCODE {
                    record(Req::SourceDestroy(sender));
                } else if compositors.contains(&sender)
                    && opcode == wl_compositor::REQ_CREATE_SURFACE_OPCODE
                    && payload.len() >= 4
                {
                    surfaces.insert(u32_at(&payload, 0));
                } else if shms.contains(&sender)
                    && opcode == wl_shm::REQ_CREATE_POOL_OPCODE
                    && payload.len() >= 8
                {
                    let id = u32_at(&payload, 0);
                    let pool_size = i32_at(&payload, 4);
                    pools.insert(id);
                    record(Req::CreatePool { id, size: pool_size });
                } else if pools.contains(&sender) {
                    if opcode == wl_shm_pool::REQ_CREATE_BUFFER_OPCODE && payload.len() >= 24 {
                        let id = u32_at(&payload, 0);
                        buffers.insert(id);
                        record(Req::CreateBuffer {
                            pool: sender,
                            id,
                            offset: i32_at(&payload, 4),
                            width: i32_at(&payload, 8),
                            height: i32_at(&payload, 12),
                        });
                    } else if opcode == wl_shm_pool::REQ_DESTROY_OPCODE {
                        record(Req::DestroyPool(sender));
                    }
                } else if buffers.contains(&sender) && opcode == wl_buffer::REQ_DESTROY_OPCODE {
                    record(Req::DestroyBuffer(sender));
                } else if surfaces.contains(&sender) {
                    match opcode {
                        wl_surface::REQ_DESTROY_OPCODE => record(Req::SurfaceDestroy(sender)),
                        wl_surface::REQ_ATTACH_OPCODE if payload.len() >= 12 => {
                            record(Req::SurfaceAttach {
                                surface: sender,
                                buffer: u32_at(&payload, 0),
                                x: i32_at(&payload, 4),
                                y: i32_at(&payload, 8),
                            });
                        }
                        wl_surface::REQ_OFFSET_OPCODE if payload.len() >= 8 => {
                            record(Req::SurfaceOffset {
                                surface: sender,
                                x: i32_at(&payload, 0),
                                y: i32_at(&payload, 4),
                            });
                        }
                        wl_surface::REQ_COMMIT_OPCODE => record(Req::SurfaceCommit(sender)),
                        _ => {}
                    }
                }
            }
            Ok(())
        });

        let Ok(host) = Connection::from_socket(client) else {
            drop(server_write);
            server_thread.join().ok();
            return Ok(None);
        };
        let cleanup = CleanupGuard;
        let (host_globals, mut host_queue) =
            registry_queue_init::<HostState>(&host).expect("host registry init");
        let qh = host_queue.handle();
        let compositor =
            host_globals.bind::<WlCompositor, _, _>(&qh, 1..=4, ()).expect("bind wl_compositor");
        let surface_a = compositor.create_surface(&qh, ());
        let surface_unreg = compositor.create_surface(&qh, ());
        let surface_a_id = surface_a.id().protocol_id();
        let surface_unreg_id = surface_unreg.id().protocol_id();
        host_queue.roundtrip(&mut HostState).expect("initial roundtrip");

        let display_ptr = host.backend().display_ptr() as usize;
        let serial_guard = serial_wire::attach(display_ptr);
        assert!(serial_guard.is_some());
        host_queue.roundtrip(&mut HostState).expect("serial bind roundtrip");
        serial_wire::drain_display(display_ptr);
        host_queue.roundtrip(&mut HostState).expect("serial pointer roundtrip");

        Ok(Some(Self {
            _serial_guard: serial_guard,
            _cleanup: cleanup,
            surface_unreg: Some(surface_unreg),
            surface_a: Some(surface_a),
            compositor: Some(compositor),
            host_globals: Some(host_globals),
            host_queue: Some(host_queue),
            host: Some(host),
            surface_a_id,
            surface_unreg_id,
            display_ptr,
            server_write: Some(server_write),
            device_id,
            next_offer: SERVER_OFFER_BASE,
            reqs,
            server_thread: Some(server_thread),
        }))
    }

    fn send(&self, sender: u32, opcode: u16, payload: &[u8]) {
        let mut tx = self.server_write.as_ref().unwrap().lock().unwrap();
        send_msg(&mut tx, sender, opcode, payload).expect("send mock message");
    }

    fn roundtrip(&mut self) {
        self.host_queue.as_mut().unwrap().roundtrip(&mut HostState).expect("roundtrip");
    }

    fn sync_and_pump(&mut self) {
        self.roundtrip();
        assert!(!pump_display(self.display_ptr));
        self.roundtrip();
    }

    fn record_press(&self, surface_id: u32, serial: u32) {
        serial_wire::test_record_event(
            self.display_ptr,
            crate::platform::wayland::serial::SerialEvent::PointerEnter {
                seat: 1,
                surface: surface_id,
            },
        );
        serial_wire::test_record_event(
            self.display_ptr,
            crate::platform::wayland::serial::SerialEvent::PointerButton {
                seat: 1,
                serial,
                pressed: true,
            },
        );
    }

    fn send_enter_offer(&mut self, mime: &str, surface_id: u32, serial: u32) {
        let dev = self.device_id.load(Ordering::Acquire);
        assert_ne!(dev, 0);
        let offer = self.next_offer;
        self.next_offer += 1;
        self.send(dev, wl_data_device::EVT_DATA_OFFER_OPCODE, &offer.to_ne_bytes());
        let mut p = Vec::new();
        push_str(&mut p, mime);
        self.send(offer, wl_data_offer::EVT_OFFER_OPCODE, &p);
        self.send(offer, wl_data_offer::EVT_SOURCE_ACTIONS_OPCODE, &APP_DRAG_ACTIONS.to_ne_bytes());
        self.send(offer, wl_data_offer::EVT_ACTION_OPCODE, &DND_ACTION_MOVE.to_ne_bytes());
        let mut ep = Vec::new();
        push_u32(&mut ep, serial);
        push_u32(&mut ep, surface_id);
        push_u32(&mut ep, wl_fixed(10.0));
        push_u32(&mut ep, wl_fixed(10.0));
        push_u32(&mut ep, offer);
        self.send(dev, wl_data_device::EVT_ENTER_OPCODE, &ep);
    }

    fn send_leave(&self) {
        let dev = self.device_id.load(Ordering::Acquire);
        self.send(dev, wl_data_device::EVT_LEAVE_OPCODE, &[]);
    }

    fn snapshot_reqs(&self) -> Vec<Req> {
        self.reqs.lock().unwrap().clone()
    }

    fn teardown(&mut self, shutdown_socket: bool) -> Option<std::thread::JoinHandle<std::io::Result<()>>> {
        self._serial_guard = None;
        shutdown();
        if let Some(host) = self.host.as_ref() {
            if let Some(s) = self.surface_unreg.take() { s.destroy(); }
            if let Some(s) = self.surface_a.take() { s.destroy(); }
            if let Some(c) = self.compositor.take() {
                host.backend().destroy_object(&c.id()).ok();
            }
            if let Some(g) = self.host_globals.take() { destroy_globals(host, g); }
        }
        if let Some(q) = self.host_queue.as_mut() { q.flush().ok(); }
        if shutdown_socket && let Some(tx) = &self.server_write {
            tx.lock().unwrap_or_else(|e| e.into_inner()).shutdown(std::net::Shutdown::Both).ok();
        }
        self.server_write = None;
        self.host_queue = None;
        self.host = None;
        self.server_thread.take()
    }

    fn finish(mut self, shutdown_socket: bool) {
        if let Some(t) = self.teardown(shutdown_socket) {
            t.join().expect("server panicked").expect("server io");
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        if let Some(t) = self.teardown(true) {
            t.join().ok();
        }
    }
}

/// Simulates KWin's `DragAndDropIcon::commit()`, which accumulates the surface's retained offset
/// on every commit when a new `wl_surface.offset` request is omitted.
fn simulate_kwin_commits(reqs: &[Req], icon_surface: u32) -> Vec<(u32, (i32, i32))> {
    let mut pending_buf = 0u32;
    let mut retained_offset = (0i32, 0i32);
    let mut pos = (0i32, 0i32);
    let mut out = Vec::new();
    for r in reqs {
        match *r {
            Req::SurfaceAttach { surface, buffer, x, y } if surface == icon_surface => {
                pending_buf = buffer;
                if x != 0 || y != 0 {
                    retained_offset = (x, y);
                }
            }
            Req::SurfaceOffset { surface, x, y } if surface == icon_surface => {
                retained_offset = (x, y);
            }
            Req::SurfaceCommit(surface) if surface == icon_surface => {
                pos.0 += retained_offset.0;
                pos.1 += retained_offset.1;
                out.push((pending_buf, pos));
            }
            _ => {}
        }
    }
    out
}

fn find_pool_buffers(reqs: &[Req]) -> (u32, u32, u32) {
    let pool = reqs
        .iter()
        .find_map(|r| match *r {
            Req::CreatePool { id, size } => {
                assert_eq!(size, 8 * 4 * 4 * 2, "pool holds picture + same-size blank buffer");
                Some(id)
            }
            _ => None,
        })
        .expect("create_pool");
    let mut picture = None;
    let mut blank = None;
    for r in reqs {
        if let Req::CreateBuffer { pool: p, id, offset, width, height } = *r
            && p == pool
        {
            assert_eq!((width, height), (8, 4));
            if offset == 0 {
                picture = Some(id);
            } else if offset == 8 * 4 * 4 {
                blank = Some(id);
            }
        }
    }
    (pool, picture.expect("picture buffer"), blank.expect("blank buffer"))
}

#[test]
fn v6_icon_commits_after_start_drag_toggles_without_drift_and_destroys_with_source()
-> std::io::Result<()> {
    let Some(mut mock) = Mock::start(6, true)? else { return Ok(()) };
    let _target = install_for_display_surface(
        mock.display_ptr,
        mock.surface_a_id,
        Arc::new(|| {}),
    )
    .expect("install drop target");
    mock.roundtrip();

    mock.record_press(mock.surface_a_id, 41);
    let drag_id = alloc_drag_id();
    let obj_a = mock.surface_a.as_ref().unwrap().id();
    assert!(begin_app_drag_with_icon_for_display(
        mock.display_ptr,
        mock.surface_a_id,
        obj_a,
        drag_id,
        Some(sample_icon((-14, -9))),
    ));
    mock.roundtrip();
    let mime = active_app_drag_mime_for_display(mock.display_ptr).expect("active mime");

    // Enter registered window -> hidden; leave -> shown; repeat -> still no drift;
    // enter unregistered surface -> stays shown (no redundant commit).
    mock.send_enter_offer(&mime, mock.surface_a_id, 100);
    mock.sync_and_pump();
    mock.send_leave();
    mock.sync_and_pump();
    mock.send_enter_offer(&mime, mock.surface_a_id, 101);
    mock.sync_and_pump();
    mock.send_leave();
    mock.sync_and_pump();
    mock.send_enter_offer(&mime, mock.surface_unreg_id, 102);
    mock.sync_and_pump();

    let reqs_before_end = mock.snapshot_reqs();
    let (start_idx, source_id, icon_id) = reqs_before_end
        .iter()
        .enumerate()
        .find_map(|(i, r)| match *r {
            Req::StartDrag { source, icon, serial: 41, .. } => Some((i, source, icon)),
            _ => None,
        })
        .expect("start_drag");
    assert_ne!(icon_id, 0, "start_drag must carry the icon wl_surface");
    let first_commit_idx = reqs_before_end
        .iter()
        .position(|r| *r == Req::SurfaceCommit(icon_id))
        .expect("initial icon commit");
    assert!(
        first_commit_idx > start_idx,
        "first icon commit ({first_commit_idx}) must follow start_drag ({start_idx})"
    );
    let (pool, picture, blank) = find_pool_buffers(&reqs_before_end);

    // Every v6 attach must pass (0, 0) to avoid `invalid_offset` protocol errors.
    for r in &reqs_before_end {
        if let Req::SurfaceAttach { surface, x, y, .. } = *r
            && surface == icon_id
        {
            assert_eq!((x, y), (0, 0));
        }
    }
    let commits = simulate_kwin_commits(&reqs_before_end, icon_id);
    assert_eq!(
        commits,
        vec![
            (picture, (-14, -9)),
            (blank, (-14, -9)),
            (picture, (-14, -9)),
            (blank, (-14, -9)),
            (picture, (-14, -9)),
        ],
        "icon must swap picture/blank without drifting under KWin offset retention"
    );

    // Cancelling the source destroys the icon surface, both buffers, pool, and source.
    mock.send(source_id, wl_data_source::EVT_CANCELLED_OPCODE, &[]);
    mock.sync_and_pump();
    let reqs = mock.snapshot_reqs();
    let surf_destroy = reqs.iter().position(|r| *r == Req::SurfaceDestroy(icon_id)).expect("surface destroy");
    let src_destroy = reqs.iter().position(|r| *r == Req::SourceDestroy(source_id)).expect("source destroy");
    assert!(surf_destroy < src_destroy);
    assert!(reqs.contains(&Req::DestroyBuffer(picture)));
    assert!(reqs.contains(&Req::DestroyBuffer(blank)));
    assert!(reqs.contains(&Req::DestroyPool(pool)));

    drop(_target);
    mock.finish(false);
    Ok(())
}

#[test]
fn v4_icon_uses_attach_offset_and_local_cancel_destroys_icon() -> std::io::Result<()> {
    let Some(mut mock) = Mock::start(4, true)? else { return Ok(()) };
    let _target = install_for_display_surface(
        mock.display_ptr,
        mock.surface_a_id,
        Arc::new(|| {}),
    )
    .expect("install drop target");
    mock.roundtrip();

    mock.record_press(mock.surface_a_id, 52);
    let drag_id = alloc_drag_id();
    let obj_a = mock.surface_a.as_ref().unwrap().id();
    assert!(begin_app_drag_with_icon_for_display(
        mock.display_ptr,
        mock.surface_a_id,
        obj_a,
        drag_id,
        Some(sample_icon((-5, -3))),
    ));
    mock.roundtrip();
    let mime = active_app_drag_mime_for_display(mock.display_ptr).expect("active mime");

    mock.send_enter_offer(&mime, mock.surface_a_id, 200);
    mock.sync_and_pump();
    mock.send_leave();
    mock.sync_and_pump();

    sync_app_drag_for_display(mock.display_ptr, None);
    mock.roundtrip();

    let reqs = mock.snapshot_reqs();
    let (source_id, icon_id) = reqs
        .iter()
        .find_map(|r| match *r {
            Req::StartDrag { source, icon, .. } => Some((source, icon)),
            _ => None,
        })
        .expect("start_drag");
    assert_ne!(icon_id, 0);
    let (pool, picture, blank) = find_pool_buffers(&reqs);

    assert!(
        !reqs.iter().any(|r| matches!(r, Req::SurfaceOffset { surface, .. } if *surface == icon_id)),
        "wl_surface v4 must never emit wl_surface.offset (v5+)"
    );
    let attaches: Vec<(u32, i32, i32)> = reqs
        .iter()
        .filter_map(|r| match *r {
            Req::SurfaceAttach { surface, buffer, x, y } if surface == icon_id => {
                Some((buffer, x, y))
            }
            _ => None,
        })
        .collect();
    assert_eq!(attaches, vec![(picture, -5, -3), (blank, 0, 0), (picture, 0, 0)]);
    assert!(reqs.contains(&Req::SurfaceDestroy(icon_id)));
    assert!(reqs.contains(&Req::DestroyBuffer(picture)));
    assert!(reqs.contains(&Req::DestroyBuffer(blank)));
    assert!(reqs.contains(&Req::DestroyPool(pool)));
    assert!(reqs.contains(&Req::SourceDestroy(source_id)));

    drop(_target);
    mock.finish(false);
    Ok(())
}

#[test]
fn missing_wl_shm_falls_back_to_iconless_start_drag() -> std::io::Result<()> {
    let Some(mut mock) = Mock::start(6, false)? else { return Ok(()) };
    let _target = install_for_display_surface(
        mock.display_ptr,
        mock.surface_a_id,
        Arc::new(|| {}),
    )
    .expect("install drop target");
    mock.roundtrip();

    mock.record_press(mock.surface_a_id, 63);
    let drag_id = alloc_drag_id();
    let obj_a = mock.surface_a.as_ref().unwrap().id();
    assert!(begin_app_drag_with_icon_for_display(
        mock.display_ptr,
        mock.surface_a_id,
        obj_a,
        drag_id,
        Some(sample_icon((-2, -2))),
    ));
    mock.roundtrip();

    let reqs = mock.snapshot_reqs();
    assert!(reqs.iter().any(|r| matches!(r, Req::StartDrag { icon: 0, serial: 63, .. })));
    drop(_target);
    mock.finish(false);
    Ok(())
}

#[test]
fn dead_display_abandons_icon_without_emitting_destroy_requests() -> std::io::Result<()> {
    let Some(mut mock) = Mock::start(6, true)? else { return Ok(()) };
    let _target = install_for_display_surface(
        mock.display_ptr,
        mock.surface_a_id,
        Arc::new(|| {}),
    )
    .expect("install drop target");
    mock.roundtrip();

    mock.record_press(mock.surface_a_id, 74);
    let drag_id = alloc_drag_id();
    let obj_a = mock.surface_a.as_ref().unwrap().id();
    assert!(begin_app_drag_with_icon_for_display(
        mock.display_ptr,
        mock.surface_a_id,
        obj_a,
        drag_id,
        Some(sample_icon((-4, -4))),
    ));
    mock.roundtrip();

    let icon_id = mock
        .snapshot_reqs()
        .iter()
        .find_map(|r| match *r {
            Req::StartDrag { icon, .. } => Some(icon),
            _ => None,
        })
        .expect("start_drag");
    assert_ne!(icon_id, 0);

    mark_display_dead(mock.display_ptr);
    sync_app_drag_for_display(mock.display_ptr, None);
    drop(_target);
    mock.roundtrip();

    let reqs = mock.snapshot_reqs();
    assert!(!reqs.contains(&Req::SurfaceDestroy(icon_id)));
    mock.finish(true);
    Ok(())
}
