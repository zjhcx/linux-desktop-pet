//! Native Wayland `xdg-shell` fallback host for Wayland compositors without
//! `zwlr_layer_shell_v1` (such as GNOME / Mutter when XWayland is disabled).
//!
//! Renders a borderless transparent ARGB8888 Wayland toplevel surface with
//! click-through opaque input regions, click reactions, and interactive
//! compositor dragging via `xdg_toplevel::move_`.

use super::{AppEvent, Host, MouseButton, input_regions, rgba_to_bgra};
use crate::gfx::{Canvas, WINDOW_H, WINDOW_W};
use crate::settings::{Placement, Settings};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::io::AsFd;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const DRAG_THRESHOLD_PX: f64 = 4.0;

struct BufferSlot {
    buffer: wl_buffer::WlBuffer,
    file: File,
    size: (u32, u32),
    busy: bool,
}

struct Output {
    proxy: wl_output::WlOutput,
    scale: i32,
}

struct Inner {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    viewport: Option<wp_viewport::WpViewport>,
    seat: Option<wl_seat::WlSeat>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    buffers: Vec<BufferSlot>,
    bgra: Vec<u8>,
    events: Vec<AppEvent>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_pos: (f64, f64),
    pointer_down: bool,
    press_pos: (f64, f64),
    press_serial: u32,
    press_button: u32,
    scale: f64,
    preferred_scale: u32,
    has_fractional: bool,
    outputs: HashMap<u32, Output>,
    active_output: Option<u32>,
    configured: bool,
    geometry_dirty: bool,
    qh: QueueHandle<Inner>,
}

impl Inner {
    fn output_scale(&self) -> f64 {
        if self.has_fractional {
            self.preferred_scale.max(1) as f64 / 120.0
        } else {
            self.active_output
                .and_then(|id| self.outputs.get(&id))
                .map_or(1, |o| o.scale.max(1)) as f64
        }
    }

    fn logical_window(&self) -> (i32, i32) {
        let s = self.output_scale();
        (
            (WINDOW_W as f64 * self.scale / s).round().max(1.0) as i32,
            (WINDOW_H as f64 * self.scale / s).round().max(1.0) as i32,
        )
    }

    fn buffer_size(&self) -> (u32, u32) {
        (
            (WINDOW_W as f64 * self.scale).round().max(1.0) as u32,
            (WINDOW_H as f64 * self.scale).round().max(1.0) as u32,
        )
    }

    fn apply_geometry(&mut self) {
        let (lw, lh) = self.logical_window();
        if let Some(xs) = &self.xdg_surface {
            xs.set_window_geometry(0, 0, lw, lh);
        }
        if let Some(tl) = &self.toplevel {
            tl.set_min_size(lw, lh);
            tl.set_max_size(lw, lh);
        }
        if let Some(vp) = &self.viewport {
            vp.set_destination(lw, lh);
        } else if let Some(surface) = &self.surface {
            surface.set_buffer_scale(self.output_scale().ceil() as i32);
        }
        self.geometry_dirty = true;
    }
}

pub struct XdgHost {
    conn: Connection,
    queue: EventQueue<Inner>,
    inner: Inner,
}

impl XdgHost {
    pub fn new(settings: &Settings) -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("connect: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut inner = Inner {
            compositor: None,
            shm: None,
            wm_base: None,
            fractional: None,
            viewporter: None,
            viewport: None,
            seat: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            buffers: Vec::new(),
            bgra: Vec::new(),
            events: Vec::new(),
            pointer: None,
            pointer_pos: (0.0, 0.0),
            pointer_down: false,
            press_pos: (0.0, 0.0),
            press_serial: 0,
            press_button: 272,
            scale: settings.scale,
            preferred_scale: 120,
            has_fractional: false,
            outputs: HashMap::new(),
            active_output: None,
            configured: false,
            geometry_dirty: true,
            qh: qh.clone(),
        };
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut inner).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut inner).map_err(|e| e.to_string())?;

        let compositor = inner.compositor.clone().ok_or("no wl_compositor")?;
        let wm_base = inner
            .wm_base
            .clone()
            .ok_or("compositor does not support xdg_wm_base")?;
        if inner.shm.is_none() {
            return Err("no wl_shm".into());
        }

        let surface = compositor.create_surface(&qh, ());
        if let Some(f) = &inner.fractional {
            f.get_fractional_scale(&surface, &qh, ());
        }
        if let Some(v) = &inner.viewporter {
            inner.viewport = Some(v.get_viewport(&surface, &qh, ()));
        }
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        let pet_name = crate::settings::pet_name();
        toplevel.set_title(pet_name.into());
        toplevel.set_app_id(pet_name.into());

        inner.surface = Some(surface);
        inner.xdg_surface = Some(xdg_surface);
        inner.toplevel = Some(toplevel);
        inner.apply_geometry();
        inner.surface.as_ref().unwrap().commit();

        queue.roundtrip(&mut inner).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut inner).map_err(|e| e.to_string())?;
        inner.apply_geometry();
        inner.surface.as_ref().unwrap().commit();
        queue.roundtrip(&mut inner).map_err(|e| e.to_string())?;
        Ok(Self { conn, queue, inner })
    }

    fn free_slot(&mut self, size: (u32, u32)) -> Result<Option<usize>, String> {
        let i = match self.inner.buffers.iter().position(|b| !b.busy) {
            Some(i) => i,
            None if self.inner.buffers.len() < 2 => self.inner.buffers.len(),
            None => return Ok(None),
        };
        if i < self.inner.buffers.len() && self.inner.buffers[i].size == size {
            return Ok(Some(i));
        }
        let (w, h) = size;
        let file = tempfile::tempfile().map_err(|e| e.to_string())?;
        let len = w
            .checked_mul(h)
            .and_then(|v| v.checked_mul(4))
            .ok_or("buffer dimensions overflow")?;
        file.set_len(len as u64).map_err(|e| e.to_string())?;
        let pool = self.inner.shm.as_ref().unwrap().create_pool(
            file.as_fd(),
            len as i32,
            &self.inner.qh,
            (),
        );
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            (w * 4) as i32,
            wl_shm::Format::Argb8888,
            &self.inner.qh,
            (),
        );
        pool.destroy();
        let slot = BufferSlot {
            buffer,
            file,
            size,
            busy: false,
        };
        if i < self.inner.buffers.len() {
            self.inner.buffers[i].buffer.destroy();
            self.inner.buffers[i] = slot;
        } else {
            self.inner.buffers.push(slot);
        }
        Ok(Some(i))
    }
}

fn apply_input_region(inner: &Inner, canvas: &Canvas) {
    let surface = inner.surface.as_ref().unwrap();
    let region = inner
        .compositor
        .as_ref()
        .unwrap()
        .create_region(&inner.qh, ());
    let (lw, lh) = inner.logical_window();
    let (rx, ry) = (
        lw as f64 / canvas.width as f64,
        lh as f64 / canvas.height as f64,
    );
    for (x, y, w, h) in input_regions(canvas) {
        let left = (x as f64 * rx).floor() as i32;
        let top = (y as f64 * ry).floor() as i32;
        let right = ((x as f64 + w as f64) * rx).ceil() as i32;
        let bottom = ((y as f64 + h as f64) * ry).ceil() as i32;
        region.add(left, top, right - left, bottom - top);
    }
    surface.set_input_region(Some(&region));
    region.destroy();
}

impl Host for XdgHost {
    fn present(&mut self, canvas: &Canvas) -> Result<bool, String> {
        if !self.inner.configured {
            return Ok(false);
        }
        let size = self.size();
        let Some(i) = self.free_slot(size)? else {
            return Ok(false);
        };
        let resized;
        let c = if (canvas.width, canvas.height) == size {
            canvas
        } else {
            resized = canvas.resize(size.0, size.1);
            &resized
        };
        rgba_to_bgra(&c.buf, &mut self.inner.bgra);
        let slot = &mut self.inner.buffers[i];
        slot.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        slot.file
            .write_all(&self.inner.bgra)
            .map_err(|e| e.to_string())?;
        apply_input_region(&self.inner, c);
        let slot = &mut self.inner.buffers[i];
        slot.busy = true;
        let surface = self.inner.surface.as_ref().unwrap();
        surface.attach(Some(&slot.buffer), 0, 0);
        surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        surface.commit();
        self.inner.geometry_dirty = false;
        self.conn.flush().map_err(|e| e.to_string())?;
        Ok(true)
    }

    fn size(&self) -> (u32, u32) {
        self.inner.buffer_size()
    }

    fn set_scale(&mut self, scale: f64) {
        self.inner.scale = scale;
        self.inner.apply_geometry();
    }

    fn placement(&self) -> Placement {
        Placement {
            right: 4,
            bottom: 20,
        }
    }

    fn dragging(&self) -> bool {
        self.inner.pointer_down
    }

    fn poll_events(&mut self) -> Vec<AppEvent> {
        if let Some(guard) = self.conn.prepare_read()
            && let Err(e) = guard.read()
            && !matches!(&e, wayland_client::backend::WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
        {
            eprintln!("Wayland xdg-shell read: {e}");
            self.inner.events.push(AppEvent::Disconnected);
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.inner) {
            eprintln!("Wayland xdg-shell dispatch: {e}");
            self.inner.events.push(AppEvent::Disconnected);
        }
        if self.inner.geometry_dirty {
            self.inner.events.push(AppEvent::GeometryChanged);
        }
        std::mem::take(&mut self.inner.events)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Inner {
    fn event(
        s: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => s.compositor = Some(registry.bind(name, version.min(4), qh, ())),
                "wl_shm" => s.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => s.seat = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => {
                    let proxy = registry.bind(name, version.min(4), qh, name);
                    s.outputs.insert(name, Output { proxy, scale: 1 });
                }
                "xdg_wm_base" => {
                    s.wm_base = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    s.fractional = Some(registry.bind(name, 1, qh, ()));
                }
                "wp_viewporter" => s.viewporter = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = s.outputs.remove(&name)
                    && o.proxy.version() >= 3
                {
                    o.proxy.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Inner {
    fn event(
        s: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event
            && let Some(o) = s.outputs.get_mut(id)
        {
            o.scale = factor.max(1);
            if s.active_output == Some(*id) {
                s.apply_geometry();
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Inner {
    fn event(
        s: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::Enter { output } = event {
            s.active_output = s
                .outputs
                .iter()
                .find(|(_, o)| o.proxy == output)
                .map(|(id, _)| *id);
            s.apply_geometry();
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Inner {
    fn event(
        s: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(slot) = s.buffers.iter_mut().find(|slot| &slot.buffer == buffer)
        {
            slot.busy = false;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Inner {
    fn event(
        s: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(c),
        } = event
            && c.contains(wl_seat::Capability::Pointer)
            && s.pointer.is_none()
        {
            s.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Inner {
    fn event(
        s: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                s.pointer_pos = (surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                s.pointer_pos = (surface_x, surface_y);
                if s.pointer_down && s.press_button == 272 {
                    let dist = (surface_x - s.press_pos.0).abs()
                        + (surface_y - s.press_pos.1).abs();
                    if dist >= DRAG_THRESHOLD_PX
                        && let (Some(tl), Some(seat)) = (&s.toplevel, &s.seat)
                    {
                        tl._move(seat, s.press_serial);
                        s.pointer_down = false;
                        s.events.push(AppEvent::Dragged);
                    }
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(state),
                ..
            } if [272, 273, 274].contains(&button) => {
                if state == wl_pointer::ButtonState::Pressed {
                    s.pointer_down = true;
                    s.press_serial = serial;
                    s.press_button = button;
                    s.press_pos = s.pointer_pos;
                } else if s.pointer_down {
                    s.pointer_down = false;
                    s.events.push(AppEvent::Click(match button {
                        273 => MouseButton::Right,
                        274 => MouseButton::Middle,
                        _ => MouseButton::Left,
                    }));
                }
            }
            wl_pointer::Event::Leave { .. } => {
                s.pointer_down = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Inner {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Inner {
    fn event(
        s: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            s.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Inner {
    fn event(
        s: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            s.events.push(AppEvent::Closed);
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for Inner {
    fn event(
        s: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
            && (s.preferred_scale != scale || !s.has_fractional)
        {
            s.preferred_scale = scale;
            s.has_fractional = true;
            s.apply_geometry();
        }
    }
}

delegate_noop!(Inner: ignore wl_shm::WlShm);
delegate_noop!(Inner: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Inner: ignore wl_region::WlRegion);
delegate_noop!(Inner: ignore wl_compositor::WlCompositor);
delegate_noop!(Inner: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(Inner: ignore wp_viewporter::WpViewporter);
delegate_noop!(Inner: ignore wp_viewport::WpViewport);
