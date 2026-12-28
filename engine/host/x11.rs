//! X11 / XWayland fallback window host (pure Rust via `x11rb`).
//! Works on GNOME Wayland (via XWayland) as well as traditional X11 desktops,
//! providing 32-bit ARGB transparency, frameless always-on-top display,
//! click-through transparent pixels (XShape), bottom-right placement, walking,
//! and mouse click/drag interaction.

use super::{AppEvent, Host, MouseButton, input_regions, rgba_to_bgra};
use crate::gfx::{Canvas, WINDOW_H, WINDOW_W};
use crate::settings::{Placement, Settings};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, PropMode, Rectangle,
    VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const NET_WM_STATE_ADD: u32 = 1;
const DRAG_THRESHOLD_PX: i32 = 4;

struct Atoms {
    utf8_string: Atom,
    wm_protocols: Atom,
    wm_delete_window: Atom,
    motif_wm_hints: Atom,
    net_wm_name: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_utility: Atom,
    net_wm_state: Atom,
    net_wm_state_above: Atom,
    net_wm_state_sticky: Atom,
    net_wm_state_skip_taskbar: Atom,
    net_wm_state_skip_pager: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &[u8]| -> Result<Atom, String> {
            let cookie = conn
                .intern_atom(false, name)
                .map_err(|e| format!("intern_atom: {e}"))?;
            Ok(cookie
                .reply()
                .map_err(|e| format!("intern_atom reply: {e}"))?
                .atom)
        };
        Ok(Self {
            utf8_string: get(b"UTF8_STRING")?,
            wm_protocols: get(b"WM_PROTOCOLS")?,
            wm_delete_window: get(b"WM_DELETE_WINDOW")?,
            motif_wm_hints: get(b"_MOTIF_WM_HINTS")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
            net_wm_window_type: get(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_utility: get(b"_NET_WM_WINDOW_TYPE_UTILITY")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_above: get(b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_sticky: get(b"_NET_WM_STATE_STICKY")?,
            net_wm_state_skip_taskbar: get(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_skip_pager: get(b"_NET_WM_STATE_SKIP_PAGER")?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct MonitorRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn clamp_margins(right: i32, bottom: i32, screen: (i32, i32), window: (i32, i32)) -> (i32, i32) {
    (
        right.clamp(0, (screen.0 - window.0).max(0)),
        bottom.clamp(0, (screen.1 - window.1).max(0)),
    )
}

fn scaled_size(scale: f64) -> (u32, u32) {
    (
        (WINDOW_W as f64 * scale).round().max(1.0) as u32,
        (WINDOW_H as f64 * scale).round().max(1.0) as u32,
    )
}

fn find_argb_visual(screen: &x11rb::protocol::xproto::Screen) -> Option<(u8, u32)> {
    for depth in &screen.allowed_depths {
        if depth.depth != 32 {
            continue;
        }
        for visual in &depth.visuals {
            if visual.class == VisualClass::TRUE_COLOR {
                return Some((32, visual.visual_id));
            }
        }
    }
    None
}

fn detect_monitor(
    conn: &RustConnection,
    root: Window,
    fallback_w: u16,
    fallback_h: u16,
    preferred_output: Option<&str>,
) -> MonitorRect {
    let fallback = MonitorRect {
        x: 0,
        y: 0,
        width: i32::from(fallback_w).max(1),
        height: i32::from(fallback_h).max(1),
    };
    let Ok(cookie) = conn.randr_get_monitors(root, true) else {
        return fallback;
    };
    let Ok(reply) = cookie.reply() else {
        return fallback;
    };
    if reply.monitors.is_empty() {
        return fallback;
    }

    if let Some(wanted) = preferred_output {
        for m in &reply.monitors {
            if let Ok(name_cookie) = conn.get_atom_name(m.name)
                && let Ok(name_reply) = name_cookie.reply()
                && String::from_utf8_lossy(&name_reply.name) == wanted
            {
                return MonitorRect {
                    x: i32::from(m.x),
                    y: i32::from(m.y),
                    width: i32::from(m.width).max(1),
                    height: i32::from(m.height).max(1),
                };
            }
        }
    }

    let chosen = reply
        .monitors
        .iter()
        .find(|m| m.primary)
        .unwrap_or(&reply.monitors[0]);
    MonitorRect {
        x: i32::from(chosen.x),
        y: i32::from(chosen.y),
        width: i32::from(chosen.width).max(1),
        height: i32::from(chosen.height).max(1),
    }
}

pub struct X11Host {
    conn: RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    has_shape: bool,
    atoms: Atoms,
    monitor: MonitorRect,
    scale: f64,
    right: i32,
    bottom: i32,
    win_x: i32,
    win_y: i32,
    bgra: Vec<u8>,
    pointer_down: bool,
    pointer_moved: bool,
    drag_button: u8,
    drag_start_root: (i32, i32),
    drag_start_win: (i32, i32),
    events: Vec<AppEvent>,
}

impl X11Host {
    pub fn new(settings: &Settings) -> Result<Self, String> {
        let (conn, screen_num) =
            x11rb::connect(None).map_err(|e| format!("connect X11 display: {e}"))?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or("no X11 root screen")?;
        let root = screen.root;
        let atoms = Atoms::intern(&conn)?;
        let monitor = detect_monitor(
            &conn,
            root,
            screen.width_in_pixels,
            screen.height_in_pixels,
            settings.output.as_deref(),
        );

        let env_margin = |key: &str, default| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or(default)
                .max(0)
        };
        let placement = Placement::load().unwrap_or(Placement {
            right: env_margin("PET_MARGIN_RIGHT", 4),
            bottom: env_margin("PET_MARGIN_BOTTOM", 20),
        });

        let (w, h) = scaled_size(settings.scale);
        let (right, bottom) = clamp_margins(
            placement.right,
            placement.bottom,
            (monitor.width, monitor.height),
            (w as i32, h as i32),
        );
        let win_x = monitor.x + (monitor.width - w as i32 - right).max(0);
        let win_y = monitor.y + (monitor.height - h as i32 - bottom).max(0);

        let (depth, visual, colormap_opt) = match find_argb_visual(screen) {
            Some((d, vis)) => {
                let cmap = conn.generate_id().map_err(|e| format!("generate colormap id: {e}"))?;
                conn.create_colormap(ColormapAlloc::NONE, cmap, root, vis)
                    .map_err(|e| format!("create_colormap: {e}"))?;
                (d, vis, Some(cmap))
            }
            None => (screen.root_depth, screen.root_visual, None),
        };

        let override_redirect = std::env::var("PET_X11_OVERRIDE_REDIRECT")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let win = conn.generate_id().map_err(|e| format!("generate window id: {e}"))?;
        let mut aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            );
        if let Some(cmap) = colormap_opt {
            aux = aux.colormap(cmap);
        }
        if override_redirect {
            aux = aux.override_redirect(1);
        }

        conn.create_window(
            depth,
            win,
            root,
            win_x as i16,
            win_y as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )
        .map_err(|e| format!("create_window: {e}"))?;

        let gc = conn.generate_id().map_err(|e| format!("generate gc id: {e}"))?;
        conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
            .map_err(|e| format!("create_gc: {e}"))?;

        let pet_name = crate::settings::pet_name();
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            pet_name.as_bytes(),
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms.net_wm_name,
            atoms.utf8_string,
            pet_name.as_bytes(),
        );
        let wm_class = format!("{pet_name}\0desktop-pet\0");
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            wm_class.as_bytes(),
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.wm_protocols,
            AtomEnum::ATOM,
            &[atoms.wm_delete_window],
        );

        // Frameless window via _MOTIF_WM_HINTS (flags = MWM_HINTS_DECORATIONS (2), decorations = 0).
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.motif_wm_hints,
            atoms.motif_wm_hints,
            &[2, 0, 0, 0, 0],
        );

        // Do not steal keyboard focus when clicked: WM_HINTS flags = InputHint (1), input = 0.
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[1, 0, 0, 0, 0, 0, 0, 0, 0],
        );

        // Utility type avoids taskbar/panel strut interference while allowing positioning and above state.
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_window_type,
            AtomEnum::ATOM,
            &[atoms.net_wm_window_type_utility],
        );

        let initial_states = [
            atoms.net_wm_state_above,
            atoms.net_wm_state_sticky,
            atoms.net_wm_state_skip_taskbar,
            atoms.net_wm_state_skip_pager,
        ];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_state,
            AtomEnum::ATOM,
            &initial_states,
        );

        // Fixed size & explicit initial position hints.
        Self::apply_size_hints(&conn, win, win_x, win_y, w, h);

        let has_shape = conn
            .shape_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        conn.map_window(win).map_err(|e| format!("map_window: {e}"))?;

        // Re-assert position and EWMH states after mapping for WMs like Mutter/XWayland.
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new().x(win_x).y(win_y),
        );
        Self::send_wm_state(
            &conn,
            root,
            win,
            atoms.net_wm_state,
            atoms.net_wm_state_above,
            atoms.net_wm_state_sticky,
        );
        Self::send_wm_state(
            &conn,
            root,
            win,
            atoms.net_wm_state,
            atoms.net_wm_state_skip_taskbar,
            atoms.net_wm_state_skip_pager,
        );

        conn.flush().map_err(|e| format!("flush X11: {e}"))?;

        Ok(Self {
            conn,
            win,
            gc,
            depth,
            has_shape,
            atoms,
            monitor,
            scale: settings.scale,
            right,
            bottom,
            win_x,
            win_y,
            bgra: Vec::new(),
            pointer_down: false,
            pointer_moved: false,
            drag_button: 1,
            drag_start_root: (0, 0),
            drag_start_win: (win_x, win_y),
            events: Vec::new(),
        })
    }

    fn apply_size_hints(conn: &RustConnection, win: Window, x: i32, y: i32, w: u32, h: u32) {
        // ICCCM WM_SIZE_HINTS: flags = USPosition(1) | PPosition(4) | PSize(8) | PMinSize(16) | PMaxSize(32)
        let flags: u32 = 1 | 4 | 8 | 16 | 32;
        let data: [u32; 18] = [
            flags,
            x as u32,
            y as u32,
            w,
            h,
            w,
            h,
            w,
            h,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &data,
        );
    }

    fn send_wm_state(
        conn: &RustConnection,
        root: Window,
        win: Window,
        state_atom: Atom,
        first: Atom,
        second: Atom,
    ) {
        let ev = ClientMessageEvent::new(
            32,
            win,
            state_atom,
            [NET_WM_STATE_ADD, first, second, 1, 0],
        );
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = conn.send_event(false, root, mask, ev);
    }

    fn apply_position(&mut self) -> Result<(), String> {
        let (w, h) = scaled_size(self.scale);
        (self.right, self.bottom) = clamp_margins(
            self.right,
            self.bottom,
            (self.monitor.width, self.monitor.height),
            (w as i32, h as i32),
        );
        self.win_x = self.monitor.x + (self.monitor.width - w as i32 - self.right).max(0);
        self.win_y = self.monitor.y + (self.monitor.height - h as i32 - self.bottom).max(0);
        self.conn
            .configure_window(
                self.win,
                &ConfigureWindowAux::new().x(self.win_x).y(self.win_y),
            )
            .map_err(|e| format!("configure_window: {e}"))?;
        self.conn.flush().map_err(|e| format!("flush X11: {e}"))
    }

    fn apply_input_shape(&self, canvas: &Canvas) {
        if !self.has_shape {
            return;
        }
        let rects: Vec<Rectangle> = input_regions(canvas)
            .into_iter()
            .map(|(x, y, w, h)| Rectangle {
                x: x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                y: y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                width: w.min(u16::MAX as u32) as u16,
                height: h.min(u16::MAX as u32) as u16,
            })
            .collect();
        let _ = self.conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            self.win,
            0,
            0,
            &rects,
        );
        // Without a 32-bit ARGB compositor visual, also shape the bounding region
        // so the pet is cleanly cut out instead of framed by a solid rectangle.
        if self.depth != 32 {
            let _ = self.conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::BOUNDING,
                ClipOrdering::UNSORTED,
                self.win,
                0,
                0,
                &rects,
            );
        }
    }
}

impl Host for X11Host {
    fn present(&mut self, canvas: &Canvas) -> Result<bool, String> {
        let size = self.size();
        let resized;
        let c = if (canvas.width, canvas.height) == size {
            canvas
        } else {
            resized = canvas.resize(size.0, size.1);
            &resized
        };
        rgba_to_bgra(&c.buf, &mut self.bgra);
        self.apply_input_shape(c);

        let stride = (size.0 as usize) * 4;
        let max_req = self.conn.maximum_request_bytes().max(stride + 64);
        let rows_per_chunk = ((max_req - 64) / stride).max(1) as u32;

        let mut y = 0u32;
        while y < size.1 {
            let chunk_h = rows_per_chunk.min(size.1 - y);
            let start = (y as usize) * stride;
            let end = ((y + chunk_h) as usize) * stride;
            self.conn
                .put_image(
                    ImageFormat::Z_PIXMAP,
                    self.win,
                    self.gc,
                    size.0 as u16,
                    chunk_h as u16,
                    0,
                    y as i16,
                    0,
                    self.depth,
                    &self.bgra[start..end],
                )
                .map_err(|e| format!("put_image: {e}"))?;
            y += chunk_h;
        }
        self.conn.flush().map_err(|e| format!("flush X11: {e}"))?;
        Ok(true)
    }

    fn set_scale(&mut self, scale: f64) {
        let old = scaled_size(self.scale);
        self.scale = scale;
        let new = scaled_size(self.scale);
        self.right += (old.0 as i32 - new.0 as i32) / 2;
        (self.right, self.bottom) = clamp_margins(
            self.right,
            self.bottom,
            (self.monitor.width, self.monitor.height),
            (new.0 as i32, new.1 as i32),
        );
        self.win_x = self.monitor.x + (self.monitor.width - new.0 as i32 - self.right).max(0);
        self.win_y = self.monitor.y + (self.monitor.height - new.1 as i32 - self.bottom).max(0);
        Self::apply_size_hints(&self.conn, self.win, self.win_x, self.win_y, new.0, new.1);
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(self.win_x)
                .y(self.win_y)
                .width(new.0)
                .height(new.1),
        );
        let _ = self.conn.flush();
        self.events.push(AppEvent::GeometryChanged);
    }

    fn placement(&self) -> Placement {
        Placement {
            right: self.right,
            bottom: self.bottom,
        }
    }

    fn dragging(&self) -> bool {
        self.pointer_down
    }

    fn size(&self) -> (u32, u32) {
        scaled_size(self.scale)
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<(), String> {
        let (ww, wh) = scaled_size(self.scale);
        let next = clamp_margins(
            self.monitor.width - x - ww as i32,
            self.monitor.height - y - wh as i32,
            (self.monitor.width, self.monitor.height),
            (ww as i32, wh as i32),
        );
        if next == (self.right, self.bottom) {
            return Ok(());
        }
        (self.right, self.bottom) = next;
        self.apply_position()
    }

    fn position(&self) -> (i32, i32) {
        let (ww, wh) = scaled_size(self.scale);
        (
            (self.monitor.width - ww as i32 - self.right).max(0),
            (self.monitor.height - wh as i32 - self.bottom).max(0),
        )
    }

    fn max_x(&self) -> i32 {
        (self.monitor.width - scaled_size(self.scale).0 as i32).max(0)
    }

    fn poll_events(&mut self) -> Vec<AppEvent> {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(event)) => match event {
                    Event::ButtonPress(e) if matches!(e.detail, 1..=3) => {
                        self.pointer_down = true;
                        self.pointer_moved = false;
                        self.drag_button = e.detail;
                        self.drag_start_root = (i32::from(e.root_x), i32::from(e.root_y));
                        self.drag_start_win = (self.win_x, self.win_y);
                    }
                    Event::MotionNotify(e) if self.pointer_down => {
                        let dx = i32::from(e.root_x) - self.drag_start_root.0;
                        let dy = i32::from(e.root_y) - self.drag_start_root.1;
                        if self.pointer_moved || dx.abs() + dy.abs() >= DRAG_THRESHOLD_PX {
                            self.pointer_moved = true;
                            let (ww, wh) = scaled_size(self.scale);
                            let next_x = self.drag_start_win.0 + dx;
                            let next_y = self.drag_start_win.1 + dy;
                            let rel_x = next_x - self.monitor.x;
                            let rel_y = next_y - self.monitor.y;
                            self.right = self.monitor.width - rel_x - ww as i32;
                            self.bottom = self.monitor.height - rel_y - wh as i32;
                            let _ = self.apply_position();
                        }
                    }
                    Event::ButtonRelease(e)
                        if self.pointer_down && e.detail == self.drag_button =>
                    {
                        self.pointer_down = false;
                        if self.pointer_moved {
                            self.events.push(AppEvent::Dragged);
                        } else {
                            self.events.push(AppEvent::Click(match e.detail {
                                2 => MouseButton::Middle,
                                3 => MouseButton::Right,
                                _ => MouseButton::Left,
                            }));
                        }
                    }
                    Event::Expose(e) if e.count == 0 => {
                        self.events.push(AppEvent::GeometryChanged);
                    }
                    Event::ClientMessage(e)
                        if e.type_ == self.atoms.wm_protocols
                            && e.data.as_data32()[0] == self.atoms.wm_delete_window =>
                    {
                        self.events.push(AppEvent::Closed);
                    }
                    Event::DestroyNotify(_) => {
                        self.events.push(AppEvent::Closed);
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(e) => {
                    eprintln!("X11 event error: {e}");
                    self.events.push(AppEvent::Disconnected);
                    break;
                }
            }
        }
        std::mem::take(&mut self.events)
    }
}

impl Drop for X11Host {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_scaled_size_and_clamping() {
        assert_eq!(scaled_size(1.0), (WINDOW_W, WINDOW_H));
        assert_eq!(scaled_size(0.5), (WINDOW_W / 2, WINDOW_H / 2));
        assert_eq!(clamp_margins(2000, 900, (1920, 1080), (652, 372)), (1268, 708));
        assert_eq!(clamp_margins(-50, -10, (1920, 1080), (652, 372)), (0, 0));
    }
}
