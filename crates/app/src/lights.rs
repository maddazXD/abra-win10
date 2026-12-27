use crate::dock::menu::{Menu, MENU_CLOSE, MENU_PICK};
use crate::prefs;
use nacre_core::beak;
use nacre_core::lights::{self, Button, Layer};
use nacre_ui::glass::Tier;
use nacre_platform::log;
use nacre_platform::text::{self, Style};
use nacre_platform::wins::{snapshot, tracker};
use nacre_ui::gfx::Gfx;
use nacre_ui::host::{attach, Host, Surface};
use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::core::w;
use windows::UI::Composition::{CompositionStretch, Compositor, SpriteVisual};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CAPTION_BUTTON_BOUNDS};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Vector2;

const WM_LIGHTS: u32 = WM_APP + 162;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_POPUPSYSTEMMENU: u32 = 0x0313;
const SC_DRAGMOVE: u32 = 0xF012;
const T_WATCH: usize = 1;
const T_SETTLE: usize = 2;
const T_TILE: usize = 3;
const TILE_HOVER_MS: u32 = 650;
const CORNER: f32 = 0.0;
const TITLE_PX: f32 = 13.0;

static LIGHTS_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, PartialEq)]
struct Bar {
    w: i32,
    h: i32,
    frame_w: i32,
    bg: [u8; 3],
    title: String,
    scale: f32,
    buttons: (i32, i32),
}

struct Lights {
    hwnd: HWND,
    comp: Compositor,
    gfx: Gfx,
    surface: Surface,
    sprite: SpriteVisual,
    target: isize,
    bar: Option<Bar>,
    bg_for: isize,
    bg: [u8; 3],
    down: Option<Button>,
    drawn: Option<(Bar, Option<Button>)>,
    shown: bool,
    skipped: isize,
    region: (i32, i32, i32),
    menu: Option<Menu>,
    tile_armed: bool,
    seen: Option<((i32, i32, i32), std::time::Instant)>,
}

const T_SYNC: usize = 4;
const MAX_WINDOWS: usize = 12;

thread_local! {
    // Satu lapisan tombol untuk tiap jendela.
    static LIGHTS: RefCell<Vec<Lights>> = const { RefCell::new(Vec::new()) };
    static HOST: RefCell<Option<(Compositor, Gfx)>> = const { RefCell::new(None) };
}

fn with<R>(hwnd: HWND, f: impl FnOnce(&mut Lights) -> R) -> Option<R> {
    LIGHTS.with(|c| c.try_borrow_mut().ok().and_then(|mut v| v.iter_mut().find(|l| l.hwnd == hwnd).map(f)))
}

fn hook(event: u32, hwnd: isize) {
    let h = LIGHTS_HWND.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_LIGHTS, WPARAM(event as usize), LPARAM(hwnd));
        }
    }
}

fn noop() {}

unsafe fn new_window(width: i32) -> windows_core::Result<HWND> {
    let hi: HINSTANCE = GetModuleHandleW(None)?.into();
    CreateWindowExW(
        WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("AbraLights"),
        w!("abra-lights"),
        WS_POPUP,
        0, 0, width, 20,
        None, None, Some(hi), None,
    )
}

fn create(comp: &Compositor, gfx: &Gfx, target: isize) -> windows_core::Result<Lights> {
    let hwnd = unsafe { new_window(60)? };
    let surface = attach(comp, hwnd, (60.0, 20.0))?;
    let sprite = comp.CreateSpriteVisual()?;
    surface.root.Children()?.InsertAtTop(&sprite)?;
    Ok(Lights {
        hwnd,
        comp: comp.clone(),
        gfx: gfx.clone(),
        surface,
        sprite,
        target,
        bar: None,
        bg_for: 0,
        bg: [255, 255, 255],
        down: None,
        drawn: None,
        shown: false,
        skipped: 0,
        region: (0, 0, 0),
        menu: None,
        tile_armed: false,
        seen: None,
    })
}

unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> windows_core::BOOL {
    let list = &mut *(lp.0 as *mut Vec<isize>);
    let h = hwnd.0 as isize;
    if list.len() < MAX_WINDOWS && eligible(h) {
        list.push(h);
    }
    true.into()
}

fn sync_all() {
    let mut wanted: Vec<isize> = Vec::new();
    if enabled() {
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&mut wanted as *mut _ as isize));
        }
    }
    let Some((dead, missing)) = LIGHTS.with(|c| {
        let mut v = c.try_borrow_mut().ok()?;
        let (keep, dead): (Vec<_>, Vec<_>) = v.drain(..).partition(|l| wanted.contains(&l.target));
        *v = keep;
        let missing: Vec<isize> = wanted.iter().copied().filter(|h| !v.iter().any(|l| l.target == *h)).collect();
        Some((dead, missing))
    }) else {
        return;
    };
    for d in dead {
        unsafe {
            let _ = DestroyWindow(d.hwnd);
        }
    }
    if let Some((comp, gfx)) = HOST.with(|h| h.borrow().clone()) {
        for target in missing {
            if let Ok(l) = create(&comp, &gfx, target) {
                LIGHTS.with(|c| {
                    if let Ok(mut v) = c.try_borrow_mut() {
                        v.push(l);
                    }
                });
            }
        }
    }
    LIGHTS.with(|c| {
        if let Ok(mut v) = c.try_borrow_mut() {
            for l in v.iter_mut().filter(|l| l.down.is_none()) {
                l.place(true);
            }
        }
    });
}

fn on_event(control: HWND, ev: u32, h: isize) {
    let for_target = |f: &dyn Fn(&mut Lights)| {
        LIGHTS.with(|c| {
            if let Ok(mut v) = c.try_borrow_mut() {
                if let Some(l) = v.iter_mut().find(|l| l.target == h) {
                    f(l);
                }
            }
        })
    };
    match ev {
        tracker::EV_LOCATION => for_target(&|l| l.place(false)),
        tracker::EV_MOVESIZE_END => for_target(&|l| l.place(true)),
        tracker::EV_MINIMIZE_START | tracker::EV_DESTROY => for_target(&|l| l.hide()),
        _ => {}
    }
    if ev != tracker::EV_LOCATION {
        unsafe {
            SetTimer(Some(control), T_SYNC, 80, None);
        }
    }
}

pub fn init(host: &Host) -> windows_core::Result<()> {
    unsafe {
        let hi: HINSTANCE = GetModuleHandleW(None)?.into();
        RegisterClassW(&WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: hi,
            lpszClassName: w!("AbraLights"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        // Jendela pengendali: tidak pernah ditampilkan.
        let control = new_window(1)?;
        let gfx = Gfx::shared(&host.compositor)?;
        HOST.with(|h| *h.borrow_mut() = Some((host.compositor.clone(), gfx)));
        LIGHTS_HWND.store(control.0 as isize, Ordering::Relaxed);
        prefs::listen(control);
        tracker::install(noop);
        tracker::install_fx(hook);
        SetTimer(Some(control), T_WATCH, 500, None);
        sync_all();
        log::line("lights", "siap");
    }
    Ok(())
}
fn enabled() -> bool {
    prefs::get().traffic_lights
}

fn eligible(h: isize) -> bool {
    unsafe {
        let hw = HWND(h as *mut _);
        if h == 0 || !IsWindow(Some(hw)).as_bool() || !IsWindowVisible(hw).as_bool() || IsIconic(hw).as_bool() {
            return false;
        }
        let style = GetWindowLongPtrW(hw, GWL_STYLE) as u32;
        let ex = GetWindowLongPtrW(hw, GWL_EXSTYLE) as u32;
        if style & WS_CAPTION.0 != WS_CAPTION.0 || style & WS_SYSMENU.0 == 0 || ex & WS_EX_TOOLWINDOW.0 != 0 || ex & WS_EX_TOPMOST.0 != 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hw, Some(&mut pid));
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hw, windows::Win32::Graphics::Dwm::DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        cloaked == 0 && pid != std::process::id()
    }
}

struct Geometry {
    x: i32,
    y: i32,
    frame_w: i32,
    caption_h: i32,
    buttons_left: i32,
    scale: f32,
    compact: bool,
}

fn geometry(h: isize) -> Option<Geometry> {
    let (fx, fy, fw, _) = snapshot::frame_rect(h)?;
    unsafe {
        let hw = HWND(h as *mut _);
        let dpi = GetDpiForWindow(hw).max(96);
        let scale = dpi as f32 / 96.0;
        let caption = GetSystemMetricsForDpi(SM_CYCAPTION, dpi);
        let mut client = POINT::default();
        if !ClientToScreen(hw, &mut client).as_bool() {
            return None;
        }
        let mut caption_h = client.y - fy;
        // Baris menu klasik (mis. Notepad) berada di atas client area: jangan ditutupi.
        let mut menu = windows::Win32::UI::WindowsAndMessaging::MENUBARINFO {
            cbSize: std::mem::size_of::<windows::Win32::UI::WindowsAndMessaging::MENUBARINFO>() as u32,
            ..Default::default()
        };
        if windows::Win32::UI::WindowsAndMessaging::GetMenuBarInfo(hw, windows::Win32::UI::WindowsAndMessaging::OBJID_MENU, 0, &mut menu).is_ok()
            && menu.rcBar.top > fy
            && menu.rcBar.top < client.y
        {
            caption_h = menu.rcBar.top - fy;
        }
        // Aplikasi UWP (mis. Settings) tidak melaporkan tinggi title bar: pakai 32 px standar.
        let mut cls = [0u16; 64];
        let len = windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hw, &mut cls).max(0) as usize;
        // Title bar buatan sendiri (Brave, Electron, UWP): cukup ganti tombol di kanan,
        // supaya tab dan tombol kembali di kiri tidak tertutup.
        let uwp = String::from_utf16_lossy(&cls[..len]) == "ApplicationFrameWindow";
        let compact = uwp || caption_h < caption * 3 / 4 || caption_h > caption * 3;
        if compact {
            if GetWindowLongPtrW(hw, GWL_STYLE) as u32 & WS_MINIMIZEBOX.0 == 0 {
                return None;
            }
            caption_h = (32.0 * scale).round() as i32;
        }
        let mut win = RECT::default();
        GetWindowRect(hw, &mut win).ok()?;
        let mut b = RECT::default();
        let buttons_left = if DwmGetWindowAttribute(hw, DWMWA_CAPTION_BUTTON_BOUNDS, &mut b as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).is_ok() && b.right > b.left {
            win.left + b.left
        } else {
            fx + fw - (138.0 * scale) as i32
        };
        // Jendela yang menjorok ke bawah menu bar: jangan gambar tombol di atasnya.
        {
            use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(MonitorFromWindow(hw, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() && fy < mi.rcWork.top {
                return None;
            }
        }
        let mut buttons_left = buttons_left.min(fx + fw);
        let native = fx + fw - buttons_left;
        if compact && (native < (90.0 * scale) as i32 || native > (200.0 * scale) as i32) {
            buttons_left = fx + fw - (138.0 * scale) as i32;
        }
        Some(Geometry { x: fx, y: fy, frame_w: fw, caption_h, buttons_left, scale, compact })
    }
}

fn sample(x: i32, y: i32) -> Option<[u8; 3]> {
    unsafe {
        let dc = GetDC(None);
        let c = GetPixel(dc, x, y);
        ReleaseDC(None, dc);
        (c.0 != u32::MAX).then(|| [(c.0 & 0xFF) as u8, ((c.0 >> 8) & 0xFF) as u8, ((c.0 >> 16) & 0xFF) as u8])
    }
}

fn title_of(h: isize) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(HWND(h as *mut _), &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

impl Lights {
    fn hide(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }
        self.down = None;
    }


    fn place(&mut self, resample: bool) {
        let h = self.target;
        if !enabled() || !eligible(h) {
            self.hide();
            return;
        }
        let Some(g) = geometry(h) else {
            if self.skipped != h {
                log::line("lights", &format!("hwnd={h} tanpa title bar standar, dilewati"));
                self.skipped = h;
            }
            self.hide();
            return;
        };
        let (bw, bh) = lights::size(g.scale);
        // Mode "selalu di kiri": satu jendela selebar penuh, dipotong jadi bagian kiri dan kanan.
        let split = g.compact && prefs::get().lights_left;
        let right_only = g.compact && !split;
        let left = if right_only { g.buttons_left } else { g.x };
        let w = g.x + g.frame_w - left;
        if w < bw as i32 * 2 {
            self.hide();
            return;
        }
        let cy = g.caption_h / 2;
        // Tunggu jendela diam sebentar (animasi buka/geser) sebelum mengambil warna pertama.
        if self.bg_for != h {
            let now = (g.x, g.y, g.frame_w);
            match self.seen {
                Some((at, since)) if at == now => {
                    if since.elapsed() < std::time::Duration::from_millis(400) {
                        return;
                    }
                }
                _ => {
                    self.seen = Some((now, std::time::Instant::now()));
                    return;
                }
            }
        }
        if resample || self.bg_for != h {
            // Ambil warna hanya kalau titiknya benar-benar milik jendela ini (tidak tertutup).
            let (sx, sy) = (g.buttons_left - (6.0 * g.scale) as i32, g.y + cy);
            let owner = unsafe { GetAncestor(WindowFromPoint(POINT { x: sx, y: sy }), GA_ROOT) };
            if owner.0 as isize == h {
                if let Some(c) = sample(sx, sy) {
                    self.bg = c;
                    self.bg_for = h;
                }
            }
        }
        if self.bg_for != h {
            self.hide();
            return;
        }
        let bx = if right_only { (w - bw as i32) / 2 } else { ((lights::LEFT - lights::PAD) * g.scale).round() as i32 };
        let buttons = (bx, cy - bh as i32 / 2);
        let title = if g.compact { String::new() } else { title_of(h) };
        let bar = Bar { w, h: g.caption_h, frame_w: g.frame_w, bg: self.bg, title, scale: g.scale, buttons };
        self.bar = Some(bar);
        self.draw();
        let region = if split { (bx + bw as i32 + (8.0 * g.scale) as i32, g.buttons_left - g.x, w) } else { (0, 0, 0) };
        if region != self.region {
            self.region = region;
            unsafe {
                use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_OR};
                if split {
                    let shape = CreateRectRgn(0, 0, region.0, g.caption_h);
                    let right = CreateRectRgn(region.1, 0, region.2, g.caption_h);
                    CombineRgn(Some(shape), Some(shape), Some(right), RGN_OR);
                    let _ = DeleteObject(right.into());
                    SetWindowRgn(self.hwnd, Some(shape), true);
                } else {
                    SetWindowRgn(self.hwnd, None, true);
                }
            }
        }
        unsafe {
            let hw = HWND(h as *mut _);
            let prev = GetWindow(hw, GW_HWNDPREV).unwrap_or_default();
            // Letakkan tepat di atas jendela sasaran, jangan naikkan ke depan jendela lain.
            let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let after = if prev == self.hwnd {
                flags |= SWP_NOZORDER;
                HWND_TOP
            } else if !prev.0.is_null() && (GetWindowLongPtrW(prev, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 == 0 {
                prev
            } else {
                HWND_TOP
            };
            let _ = SetWindowPos(self.hwnd, Some(after), left, g.y, w, g.caption_h, flags);
        }
        self.shown = true;
    }

    fn draw(&mut self) {
        let Some(bar) = self.bar.clone() else { return };
        let key = (bar.clone(), self.down);
        if self.drawn.as_ref() == Some(&key) {
            return;
        }
        let (bw, bh, buttons) = lights::render(bar.scale, self.down);
        let style = Style { px: (TITLE_PX * bar.scale).round() as i32, weight: 600 };
        let pad = (8.0 * bar.scale) as i32;
        let left_limit = bar.buttons.0 + bw as i32 + pad;
        let room = bar.w - pad - left_limit;
        let mut label = bar.title.clone();
        let mut tw = text::measure(&label, &style).0;
        while tw > room && !label.is_empty() {
            label.pop();
            let cut = format!("{}…", label.trim_end());
            tw = text::measure(&cut, &style).0;
            if tw <= room {
                label = cut;
                break;
            }
        }
        let th = (style.px as f32 * 1.4).ceil() as i32;
        let mask = lights::title_x(bar.frame_w, tw, left_limit, bar.w - pad).and_then(|x| text::render(&label, &style, tw + 2, th).map(|m| (x, m)));
        let mut layers = vec![Layer { bgra: &buttons, w: bw, h: bh, x: bar.buttons.0, y: bar.buttons.1, tint: None }];
        if let Some((x, m)) = &mask {
            layers.push(Layer { bgra: &m.bgra, w: m.w, h: m.h, x: *x, y: (bar.h - th) / 2, tint: Some(lights::title_color(bar.bg)) });
        }
        let px = lights::compose(bar.w as u32, bar.h as u32, bar.bg, CORNER * bar.scale, &layers);
        let go = || -> windows_core::Result<()> {
            let s = self.gfx.surface_from_bgra(bar.w as u32, bar.h as u32, &px)?;
            let brush = self.comp.CreateSurfaceBrushWithSurface(&s)?;
            brush.SetStretch(CompositionStretch::None)?;
            self.sprite.SetBrush(&brush)?;
            self.sprite.SetSize(Vector2 { X: bar.w as f32, Y: bar.h as f32 })?;
            self.surface.root.SetSize(Vector2 { X: bar.w as f32, Y: bar.h as f32 })?;
            Ok(())
        };
        if go().is_ok() {
            self.drawn = Some(key);
        }
    }

    fn local(lp: LPARAM) -> (f32, f32) {
        ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32)
    }

    fn button_at(&self, lp: LPARAM) -> Option<Button> {
        let bar = self.bar.as_ref()?;
        let (x, y) = Self::local(lp);
        lights::hit(x - bar.buttons.0 as f32, y - bar.buttons.1 as f32, bar.scale)
    }

    fn on_move(&mut self, lp: LPARAM) {
        unsafe {
            let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        let on_zoom = self.button_at(lp) == Some(Button::Zoom) && self.down.is_none();
        if on_zoom != self.tile_armed {
            self.tile_armed = on_zoom;
            unsafe {
                if on_zoom {
                    SetTimer(Some(self.hwnd), T_TILE, TILE_HOVER_MS, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), T_TILE);
                }
            }
        }
    }

    fn show_tiles(&mut self) {
        let Some(bar) = self.bar.clone() else { return };
        if self.target == 0 || !self.shown {
            return;
        }
        if self.menu.is_none() {
            self.menu = Menu::new(&self.comp, self.hwnd, bar.scale, Tier::Full).ok().map(Menu::without_keys);
        }
        let items = crate::tiling::menu();
        let mut origin = POINT::default();
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut origin);
        }
        let (cx, cy) = lights::center(Button::Zoom, bar.scale);
        let x = origin.x + bar.buttons.0 + cx as i32;
        let y = origin.y + bar.buttons.1 + (cy + (lights::DIAMETER / 2.0 + beak::GAP) * bar.scale).round() as i32;
        let comp = self.comp.clone();
        let gfx = self.gfx.clone();
        if let Some(m) = self.menu.as_mut() {
            let _ = m.show_beak(&comp, &gfx, items, x, y);
        }
    }

    fn hide_menu(&self) {
        if let Some(m) = &self.menu {
            m.hide();
        }
    }

    fn on_leave(&mut self) {
        if self.tile_armed {
            self.tile_armed = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_TILE);
            }
        }
    }

    fn on_down(&mut self, lp: LPARAM) {
        self.hide_menu();
        self.tile_armed = false;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_TILE);
        }
        self.down = self.button_at(lp);
        if self.down.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
            self.draw();
            return;
        }
        unsafe {
            let _ = ReleaseCapture();
            let _ = PostMessageW(Some(HWND(self.target as *mut _)), WM_SYSCOMMAND, WPARAM(SC_DRAGMOVE as usize), LPARAM(0));
        }
    }

    fn on_up(&mut self, lp: LPARAM) {
        let Some(pressed) = self.down.take() else { return };
        unsafe {
            let _ = ReleaseCapture();
        }
        self.draw();
        if self.button_at(lp) == Some(pressed) {
            self.act(pressed);
        }
    }

    fn on_double(&mut self, lp: LPARAM) {
        if self.button_at(lp).is_none() {
            self.act(Button::Zoom);
        }
    }

    fn on_right(&mut self, lp: LPARAM) {
        let (x, y) = Self::local(lp);
        let mut p = POINT { x: x as i32, y: y as i32 };
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut p);
            let packed = ((p.y as u32 & 0xFFFF) << 16) | (p.x as u32 & 0xFFFF);
            let _ = PostMessageW(Some(HWND(self.target as *mut _)), WM_POPUPSYSTEMMENU, WPARAM(0), LPARAM(packed as isize));
        }
    }

    fn act(&mut self, b: Button) {
        let t = HWND(self.target as *mut _);
        let cmd = match b {
            Button::Close => SC_CLOSE,
            Button::Minimize => SC_MINIMIZE,
            Button::Zoom => {
                if unsafe { IsZoomed(t) }.as_bool() {
                    SC_RESTORE
                } else {
                    SC_MAXIMIZE
                }
            }
        };
        let ok = unsafe { PostMessageW(Some(t), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0)) }.is_ok();
        log::line("lights", &format!("{b:?} hwnd={} ok={ok}", self.target));
        if b != Button::Zoom {
            self.hide();
        }
        unsafe {
            SetTimer(Some(self.hwnd), T_SETTLE, 250, None);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LIGHTS => {
            on_event(hwnd, wp.0 as u32, lp.0);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with(hwnd, |l| l.on_move(lp));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(hwnd, |l| l.on_leave());
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            with(hwnd, |l| l.on_down(lp));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            with(hwnd, |l| l.on_up(lp));
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            with(hwnd, |l| l.on_double(lp));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            with(hwnd, |l| l.on_right(lp));
            LRESULT(0)
        }
        WM_TIMER => {
            match wp.0 {
                T_WATCH => sync_all(),
                T_SYNC => {
                    let _ = KillTimer(Some(hwnd), T_SYNC);
                    sync_all();
                }
                T_SETTLE => {
                    let _ = KillTimer(Some(hwnd), T_SETTLE);
                    sync_all();
                }
                T_TILE => {
                    let _ = KillTimer(Some(hwnd), T_TILE);
                    with(hwnd, |l| {
                        l.tile_armed = false;
                        l.show_tiles();
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        m if m == MENU_PICK => {
            let id = wp.0;
            with(hwnd, |l| {
                l.hide_menu();
                if l.target != 0 && crate::tiling::pick(l.target, id) {
                    l.place(true);
                }
            });
            LRESULT(0)
        }
        m if m == MENU_CLOSE => {
            with(hwnd, |l| l.hide_menu());
            LRESULT(0)
        }
        prefs::WM_PREFS => {
            LIGHTS.with(|c| {
                if let Ok(mut v) = c.try_borrow_mut() {
                    v.iter_mut().for_each(|l| l.drawn = None);
                }
            });
            sync_all();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
