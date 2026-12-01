use anyhow::{bail, Context, Result};
use rscam::{Camera, Config};
use sdl2::event::Event;
use sdl2::keyboard::Keycode;
use sdl2::messagebox::{show_simple_message_box, MessageBoxFlag};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, RenderTarget, Texture};
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod font;
mod panel;
#[cfg(test)]
mod synth;
#[cfg(test)]
mod screenshot;
use panel::Panel;

const PANEL_W: usize = 320;
const PREVIEW_W: usize = 640; // display width of the camera preview

/// Candidate capture modes: prefer 720p (more pixels per QR module = faster,
/// more reliable decodes of small codes); fall back to VGA.
const MODES: &[(usize, usize, u32)] = &[(1280, 720, 10), (640, 480, 30)];

type Rgba = (u8, u8, u8, u8);

fn ensure_xdg_runtime_dir() {
    if std::env::var("XDG_RUNTIME_DIR").is_err() {
        let uid = unsafe { libc::geteuid() };
        let dir = format!("/run/user/{}", uid);
        if !std::path::Path::new(&dir).exists() {
            let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        }
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
    }
}

/// Split on `sep`, treating `\x` as an escaped character (kept as-is).
fn split_unescaped(s: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push('\\');
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == sep {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\');
    }
    parts.push(cur);
    parts
}

/// Remove backslash escapes: `\;` -> `;`, `\\` -> `\`, ...
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

/// Parse a `WIFI:T:...;S:...;P:...;H:...;;` payload (Android "Share Wi-Fi" format).
/// Returns (ssid, password, security, hidden).
fn parse_wifi_string(data: &str) -> Option<(String, String, String, bool)> {
    let payload = data.strip_prefix("WIFI:")?;
    let mut ssid = String::new();
    let mut password = String::new();
    let mut security = String::new();
    let mut hidden = false;

    for field in split_unescaped(payload, ';') {
        let parts = split_unescaped(&field, ':');
        if parts.len() < 2 {
            continue;
        }
        let key = parts[0].as_str();
        let value = unescape(&parts[1..].join(":"));
        match key {
            "S" => ssid = value,
            "P" => password = value,
            "T" => security = value,
            "H" => hidden = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if ssid.is_empty() {
        None
    } else {
        Some((ssid, password, security, hidden))
    }
}

/// Display-safe form of decoded content: Wi-Fi passwords are masked so they
/// never land in the log panel or in stdout/journald when launched from a
/// desktop launcher. The confirmation dialog still shows the real password.
fn redacted(content: &str) -> String {
    match parse_wifi_string(content) {
        Some((ssid, _pw, security, hidden)) => format!(
            "WIFI:T:{};S:{}{};P:***",
            if security.is_empty() { "WPA" } else { &security },
            ssid,
            if hidden { ";H:true" } else { "" }
        ),
        None => content.to_string(),
    }
}

fn list_video_devices() -> Vec<String> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("video") {
                found.push(format!("/dev/{}", name));
            }
        }
    }
    found.sort();
    found
}

fn fatal_popup(title: &str, msg: &str) {
    let _ = show_simple_message_box(MessageBoxFlag::ERROR, title, msg, None);
}

/// Quick brightness/contrast diagnostic: (mean, stddev) of a sampled image.
fn brightness_stats(luma: &[u8]) -> (f64, f64) {
    let step = (luma.len() / 4096).max(1);
    let samples: Vec<u64> = luma.iter().step_by(step).map(|&v| v as u64).collect();
    let n = samples.len() as f64;
    let mean = samples.iter().sum::<u64>() as f64 / n;
    let var = samples
        .iter()
        .map(|&v| (v as f64 - mean) * (v as f64 - mean))
        .sum::<f64>()
        / n;
    (mean, var.sqrt())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Scanning,
    Failed,
    Confirming,
    /// A Wi-Fi code was read but no backend can connect — copy it instead.
    WifiCopyOnly,
    CopyConfirm,
    Connecting,
    Connected,
    ConnectFailed,
    Declined,
}

impl Status {
    fn text(self) -> &'static str {
        match self {
            Status::Scanning => "SCANNING",
            Status::Failed => "READING QR - HOLD STILL",
            Status::Confirming => "CONNECT TO WIFI? Y/N",
            Status::WifiCopyOnly => "WIFI CODE - COPY ONLY",
            Status::CopyConfirm => "COPY CONTENT? C / CLICK",
            Status::Connecting => "CONNECTING...",
            Status::Connected => "CONNECTED",
            Status::ConnectFailed => "CONNECT FAILED",
            Status::Declined => "SKIPPED",
        }
    }

    fn color(self) -> Rgba {
        match self {
            Status::Scanning => (180, 190, 210, 255),
            Status::Failed => panel::WARN,
            Status::ConnectFailed => panel::ERR,
            Status::Connected => panel::OK,
            Status::Confirming => panel::ACCENT,
            Status::WifiCopyOnly => panel::WARN,
            Status::CopyConfirm => panel::DATA,
            Status::Connecting => panel::DATA,
            Status::Declined => (170, 170, 170, 255),
        }
    }
}

/// What a decoded code is waiting on: connect to wifi, or copy content.
enum Modal {
    Wifi(Pending),
    Content { text: String, kind: String },
}

#[derive(Clone, Copy, PartialEq)]
enum ModalAction {
    Connect,
    Copy,
    Skip,
}

struct BtnUi {
    rect: Rect,
    label: String,
    color: Rgba,
    action: ModalAction,
}

/// Fully computed dialog geometry: box rect, content lines and button rects,
/// all in preview-area coordinates. A pure function so drawing and mouse
/// hit-testing always agree.
struct ModalUi {
    box_rect: Rect,
    lines: Vec<(String, Rgba)>,
    buttons: Vec<BtnUi>,
}

type ModalDef = (
    &'static str,
    Vec<(String, Rgba)>,
    Vec<(&'static str, Rgba, ModalAction)>,
);

fn modal_ui(
    modal: &Modal,
    area_w: usize,
    area_h: usize,
    can_connect: bool,
) -> ModalUi {
    const LINE_H: i32 = 14;
    const BTN_H: i32 = 21;
    const PAD: i32 = 14;

    let (title, lines, buttons): ModalDef =
        match modal {
            Modal::Wifi(p) => {
                let mut wifi_lines = vec![
                    (format!("SSID: {}", p.ssid), (240, 240, 245, 255)),
                    (
                        format!(
                            "PASSWORD: {}",
                            if p.open() { "(open network)".to_string() } else { p.password.clone() }
                        ),
                        panel::DATA,
                    ),
                    (
                        format!(
                            "SECURITY: {}",
                            if p.security.is_empty() {
                                "auto".to_string()
                            } else {
                                p.security.clone()
                            }
                        ),
                        panel::DATA,
                    ),
                    (
                        if p.hidden { "(hidden network)".to_string() } else { String::new() },
                        panel::DIM,
                    ),
                ];
                if !can_connect {
                    wifi_lines.push((
                        "no nmcli installed: copy only".to_string(),
                        panel::WARN,
                    ));
                }
                (
                    "WI-FI NETWORK",
                    wifi_lines,
                    if can_connect {
                        vec![
                            ("y: CONNECT", panel::OK, ModalAction::Connect),
                            ("n: SKIP", panel::DIM, ModalAction::Skip),
                        ]
                    } else {
                        vec![
                            ("c: COPY PASSWORD", panel::DATA, ModalAction::Copy),
                            ("n: SKIP", panel::DIM, ModalAction::Skip),
                        ]
                    },
                )
            }
            Modal::Content { text, kind } => {
                let mut wrapped = panel::wrap(text, 46);
                let truncated = wrapped.len() > 10;
                wrapped.truncate(10);
                if truncated {
                    wrapped.push("...".to_string());
                }
                let mut ls: Vec<(String, Rgba)> = wrapped
                    .into_iter()
                    .map(|l| (l, (240, 240, 245, 255)))
                    .collect();
                ls.insert(0, (format!("({kind})"), panel::DIM));
                (
                    "CODE CONTENT",
                    ls,
                    vec![
                        ("c: COPY", panel::DATA, ModalAction::Copy),
                        ("n: SKIP", panel::DIM, ModalAction::Skip),
                    ],
                )
            }
        };

    let mut all: Vec<(String, Rgba)> = vec![(title.to_string(), panel::DIM)];
    all.extend(lines);

    // geometry
    let line_w = all
        .iter()
        .map(|(s, _)| font::text_width(s) as i32)
        .max()
        .unwrap_or(0);
    let btn_ws: Vec<i32> = buttons
        .iter()
        .map(|(label, _, _)| font::text_width(label) as i32 + 16)
        .collect();
    let btn_total: i32 = btn_ws.iter().sum::<i32>() + (btn_ws.len() as i32 - 1) * 12;
    let box_w = line_w.max(btn_total) + PAD * 2;
    let box_h = PAD + (all.len() as i32) * LINE_H + BTN_H + 10;
    let bx = (area_w as i32 - box_w) / 2;
    let by = (area_h as i32 - box_h) / 2;

    // buttons sit centered under the text block
    let mut btn_x = bx + (box_w - btn_total) / 2;
    let btn_y = by + PAD + all.len() as i32 * LINE_H;
    let mut btn_uis = Vec::new();
    for ((label, color, action), w) in buttons.iter().zip(&btn_ws) {
        btn_uis.push(BtnUi {
            rect: Rect::new(btn_x, btn_y, *w as u32, BTN_H as u32),
            label: label.to_string(),
            color: *color,
            action: *action,
        });
        btn_x += *w + 12;
    }

    ModalUi {
        box_rect: Rect::new(bx, by, box_w as u32, box_h as u32),
        lines: all,
        buttons: btn_uis,
    }
}

/// Wi-Fi credentials waiting for the user's confirmation.
struct Pending {
    ssid: String,
    password: String,
    security: String,
    hidden: bool,
}

impl Pending {
    fn open(&self) -> bool {
        self.password.is_empty() || self.security == "nopass"
    }
}

/// How we join a network. Detected once at startup so the dependency is
/// visible up front, not discovered after scanning.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Backend {
    Nmcli,
    /// No supported network manager: codes can still be read and copied.
    None,
}

impl Backend {
    fn detect() -> Backend {
        if which("nmcli").is_some() {
            Backend::Nmcli
        } else {
            Backend::None
        }
    }

    /// One-line description for the log panel.
    fn describe(self) -> String {
        match self {
            Backend::Nmcli => {
                let version = Command::new("nmcli")
                    .arg("--version")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .next()
                            .map(|l| l.trim().to_string())
                    })
                    .unwrap_or_else(|| "nmcli".to_string());
                format!("network: {version}")
            }
            Backend::None => "network: nmcli not found".to_string(),
        }
    }

    fn can_connect(self) -> bool {
        self == Backend::Nmcli
    }
}

/// Look for an executable on PATH.
fn which(prog: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(prog))
                .find(|p| p.is_file())
        })
}

/// Run nmcli (meant for a worker thread so the window keeps refreshing).
/// Ok(true) = connected. Err(msg) = nmcli reported a failure.
fn nmcli_connect(ssid: String, password: String, open: bool) -> Result<bool, String> {
    let mut cmd = Command::new("nmcli");
    cmd.args(["device", "wifi", "connect", &ssid]);
    if !open {
        cmd.args(["password", &password]);
    }
    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "nmcli not found — this tool connects via NetworkManager".to_string()
        } else {
            format!("failed to run nmcli: {e}")
        }
    })?;
    if output.status.success() {
        Ok(true)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Window (or surface, for screenshots) + overlay renderer.
/// Owns everything that draws.
struct Ui<'a, T: RenderTarget> {
    canvas: Canvas<T>,
    camera_tex: Texture<'a>,
    panel: Panel<'a>,
    preview_w: usize,
    preview_h: usize,
}

impl<'a, T: RenderTarget> Ui<'a, T> {
    /// Draw one frame: camera preview, panel, overlay effects.
    fn present(
        &mut self,
        status: Status,
        flash: Option<Rgba>,
        qr_bbox: Option<[i32; 4]>,
        modal: Option<&ModalUi>,
    ) {
        self.panel.sync();
        let c = &mut self.canvas;

        c.set_draw_color(Color::RGBA(0, 0, 0, 255));
        c.clear();

        // camera preview (left) and panel (right)
        c.copy(
            &self.camera_tex,
            None,
            Rect::new(0, 0, self.preview_w as u32, self.preview_h as u32),
        )
        .unwrap();
        let panel_h = self.panel.texture().query().height;
        c.copy(
            self.panel.texture(),
            None,
            Rect::new(self.preview_w as i32, 0, PANEL_W as u32, panel_h),
        )
        .unwrap();

        // dim scanner brackets at the preview corners
        c.set_draw_color(Color::RGBA(70, 80, 100, 255));
        draw_brackets(
            c,
            12,
            12,
            self.preview_w as i32 - 12,
            self.preview_h as i32 - 12,
            26,
            3,
        );

        // bright brackets around the detected QR code
        if let Some([x0, y0, x1, y1]) = qr_bbox {
            let col = match flash {
                Some((r, g, b, _)) => Color::RGBA(r, g, b, 255),
                None => Color::RGBA(240, 190, 70, 255),
            };
            c.set_draw_color(col);
            draw_brackets(c, x0, y0, x1, y1, 22, 3);
        }

        // flash border on success / failure
        if let Some((r, g, b, _)) = flash {
            c.set_draw_color(Color::RGBA(r, g, b, 230));
            for rect in border_rects(0, 0, self.preview_w as i32, self.preview_h as i32, 6) {
                let _ = c.fill_rect(rect);
            }
        }

        // status pill
        let text = status.text();
        let pw = (font::text_width(text) + 16) as u32;
        let ph = (font::GLYPH_H + 12) as u32;
        c.set_blend_mode(BlendMode::Blend);
        c.set_draw_color(Color::RGBA(8, 9, 12, 170));
        let _ = c.fill_rect(Rect::new(10, 10, pw, ph));
        let (r, g, b, a) = status.color();
        c.set_draw_color(Color::RGBA(r, g, b, a));
        draw_text(c, 18, 13, text);

        // modal dialog (wifi confirm / copy content)
        if let Some(ui) = modal {
            draw_modal(c, ui);
        }

        c.present();
    }
}

/// Corner brackets for a rectangle given as (x0, y0, x1, y1), inward.
fn draw_brackets<T: RenderTarget>(
    c: &mut Canvas<T>,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    arm: i32,
    thick: i32,
) {
    let a = arm;
    let t = thick;
    let rects = [
        Rect::new(x0, y0, a as u32, t as u32),
        Rect::new(x0, y0, t as u32, a as u32),
        Rect::new(x1 - a, y0, a as u32, t as u32),
        Rect::new(x1 - t, y0, t as u32, a as u32),
        Rect::new(x0, y1 - t, a as u32, t as u32),
        Rect::new(x0, y1 - a, t as u32, a as u32),
        Rect::new(x1 - a, y1 - t, a as u32, t as u32),
        Rect::new(x1 - t, y1 - a, t as u32, a as u32),
    ];
    for r in rects {
        let _ = c.fill_rect(r);
    }
}

/// 4 border strips around the given rect, with the given thickness.
fn border_rects(x0: i32, y0: i32, w: i32, h: i32, t: i32) -> [Rect; 4] {
    let xr = x0 + w;
    let yb = y0 + h;
    let u32t = t as u32;
    [
        Rect::new(x0, y0, w as u32, u32t),
        Rect::new(x0, yb - t, w as u32, u32t),
        Rect::new(x0, y0, u32t, h as u32),
        Rect::new(xr - t, y0, u32t, h as u32),
    ]
}

/// Modal dialog box: filled panel, border, text lines and clickable buttons.
fn draw_modal<T: RenderTarget>(c: &mut Canvas<T>, ui: &ModalUi) {
    c.set_blend_mode(BlendMode::Blend);
    let r = ui.box_rect;
    c.set_draw_color(Color::RGBA(10, 11, 16, 230));
    let _ = c.fill_rect(r);
    c.set_draw_color(Color::RGBA(150, 120, 255, 255));
    for border in border_rects(r.x(), r.y(), r.width() as i32, r.height() as i32, 2) {
        let _ = c.fill_rect(border);
    }

    for (i, (line, color)) in ui.lines.iter().enumerate() {
        let (cr, cg, cb, ca) = *color;
        c.set_draw_color(Color::RGBA(cr, cg, cb, ca));
        draw_text(c, r.x() + 14, r.y() + 10 + (i as i32) * 14, line);
    }

    for btn in &ui.buttons {
        let b = btn.rect;
        c.set_blend_mode(BlendMode::Blend);
        c.set_draw_color(Color::RGBA(28, 30, 40, 255));
        let _ = c.fill_rect(b);
        let (cr, cg, cb, ca) = btn.color;
        c.set_draw_color(Color::RGBA(cr, cg, cb, ca));
        for border in border_rects(b.x(), b.y(), b.width() as i32, b.height() as i32, 1) {
            let _ = c.fill_rect(border);
        }
        let tw = font::text_width(&btn.label) as i32;
        let tx = b.x() + ((b.width() as i32 - tw) / 2).max(2);
        let ty = b.y() + (b.height() as i32 - font::GLYPH_H as i32) / 2;
        draw_text(c, tx, ty, &btn.label);
    }
}

/// Draw a string with the embedded bitmap font onto the canvas.
fn draw_text<T: RenderTarget>(c: &mut Canvas<T>, x0: i32, y0: i32, s: &str) {
    let mut x = x0;
    for ch in s.chars() {
        for (ry, row) in font::glyph(ch).iter().enumerate() {
            let y = y0 + ry as i32;
            let mut run: Option<i32> = None;
            for (rx, bit) in row.chars().enumerate() {
                if bit == '1' {
                    if run.is_none() {
                        run = Some(rx as i32);
                    }
                } else if let Some(rs) = run.take() {
                    let _ = c.fill_rect(Rect::new(x + rs, y, (rx as i32 - rs) as u32, 1));
                }
            }
            if let Some(rs) = run.take() {
                let _ = c.fill_rect(Rect::new(
                    x + rs,
                    y,
                    (font::GLYPH_W as i32 - rs) as u32,
                    1,
                ));
            }
        }
        x += (font::GLYPH_W + 1) as i32;
    }
}

/// Convert a full-resolution YUYV frame into the downscaled IYUV preview
/// planes (Y at preview size, U/V at half). YUYV is 4:2:2; IYUV wants
/// 4:2:0, so chroma is averaged over the block that shrinks to one sample.
#[allow(clippy::too_many_arguments)]
fn preview_planes_into(
    frame: &[u8],
    cam_w: usize,
    cam_h: usize,
    pw: usize,
    ph: usize,
    y_disp: &mut [u8],
    u_disp: &mut [u8],
    v_disp: &mut [u8],
) {
    let sx = cam_w / pw; // 2 or 1
    let sy = cam_h / ph; // 2 or 1
    for yd in 0..ph {
        let src_row = (yd * sy * cam_w) * 2;
        for xd in 0..pw {
            y_disp[yd * pw + xd] = frame[src_row + xd * sx * 2];
        }
    }
    for cy in 0..ph / 2 {
        for cx in 0..pw / 2 {
            let mut u = 0u32;
            let mut v = 0u32;
            let mut n = 0u32;
            for r in 0..sy {
                for j in 0..sx {
                    let idx = (((cy * sy + r) * (cam_w / 2)) + cx * sx + j) * 4;
                    u += frame[idx + 1] as u32;
                    v += frame[idx + 3] as u32;
                    n += 1;
                }
            }
            u_disp[cy * (pw / 2) + cx] = (u / n) as u8;
            v_disp[cy * (pw / 2) + cx] = (v / n) as u8;
        }
    }
}

fn print_usage() {    println!(
        "qrcodie — decode a Wi-Fi QR code with your webcam

Usage: qrcodie [DEVICE]

  DEVICE  camera device (default: /dev/video0)

Keys: y connect, n skip, c copy, q quit. Everything happens in the
window — no terminal needed. Exits after a successful connect.

Connecting requires NetworkManager (nmcli); without it, codes are
shown with a copy button instead."
    );
}

fn main() -> Result<()> {
    ensure_xdg_runtime_dir();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return Ok(());
    }
    let device = args
        .first()
        .cloned()
        .unwrap_or_else(|| "/dev/video0".to_string());

    let sdl = sdl2::init().unwrap();
    let video = sdl.video().unwrap();

    // Initialize camera
    let mut camera = match Camera::new(&device) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!(
                "Could not open {device}: {e}\n\nDevices found:\n{}",
                list_video_devices().join("\n")
            );
            eprintln!("❌ {msg}");
            fatal_popup("qrcodie — camera error", &msg);
            bail!("could not open camera {device}");
        }
    };

    // Pick the best capture mode the camera supports (starts streaming).
    let mut cam_mode = None;
    for &(w, h, fps) in MODES {
        if camera
            .start(&Config {
                interval: (1, fps),
                resolution: (w as u32, h as u32),
                format: b"YUYV",
                ..Default::default()
            })
            .is_ok()
        {
            cam_mode = Some((w, h, fps));
            break;
        }
    }
    let (cam_w, cam_h, fps) = match cam_mode {
        Some(m) => m,
        None => {
            let msg = format!(
                "Could not start a YUYV stream on {device}.\n\nThe camera may be in use by another application."
            );
            eprintln!("❌ {msg}");
            fatal_popup("qrcodie — camera error", &msg);
            bail!("could not start camera stream on {device}");
        }
    };

    // Preview is displayed at half resolution for 720p (16:9) or 1:1 for VGA.
    let preview_w = PREVIEW_W;
    let preview_h = cam_h * PREVIEW_W / cam_w;
    let win_w = preview_w + PANEL_W;
    let win_h = preview_h;

    let window = video
        .window("qrcodie — scan a Wi-Fi QR code", win_w as u32, win_h as u32)
        .position_centered()
        .build()
        .unwrap();

    let mut canvas = window.into_canvas().build().unwrap();
    canvas.set_blend_mode(BlendMode::Blend);
    let texture_creator = canvas.texture_creator();

    let camera_tex = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, preview_w as u32, preview_h as u32)
        .unwrap();

    // Detect the network backend up front so the dependency is visible
    // immediately rather than discovered at connect time.
    let backend = Backend::detect();

    let mut panel = Panel::new(&texture_creator, PANEL_W, win_h);
    panel.log(
        &format!("camera: {device} ({cam_w}x{cam_h} @{fps}fps)"),
        panel::DIM,
    );
    if backend.can_connect() {
        panel.log(&backend.describe(), panel::DIM);
    } else {
        panel.log(&backend.describe(), panel::ERR);
        panel.log("codes can be read + copied, not connected", panel::WARN);
    }
    panel.log("show a wifi QR code to the camera", panel::DIM);
    panel.log("q: quit", panel::DIM);

    let mut ui = Ui {
        canvas,
        camera_tex,
        panel,
        preview_w,
        preview_h,
    };
    ui.present(Status::Scanning, None, None, None);

    let clipboard = video.clipboard();
    let mut event_pump = sdl.event_pump().unwrap();
    let mut last_decoded = String::new();
    let mut frame_count: u64 = 1;
    let mut status = Status::Scanning;
    let mut flash_until: u64 = 0;
    let mut flash_color: Rgba = panel::OK;
    let mut last_fail: (String, u64) = (String::new(), 0);
    let mut modal: Option<Modal> = None;
    let mut connecting: Option<JoinHandle<Result<bool, String>>> = None;
    let mut connecting_ssid: Option<String> = None;
    let mut last_decode_cost = Duration::ZERO;

    // zbar scanner: reused across frames. It scans along lines with its own
    // adaptive thresholding; retry_undecoded_regions crops+upscales small
    // codes automatically, and test_inverted handles dark-mode QR codes.
    let scanner_config = zedbar::DecoderConfig::new()
        .enable(zedbar::config::QrCode)
        .test_inverted(true)
        .retry_undecoded_regions(true)
        .scan_density(2, 2);
    let mut scanner = zedbar::Scanner::with_config(scanner_config);

    // Reusable frame buffers
    let mut y_full = vec![0u8; cam_w * cam_h];
    let mut y_disp = vec![0u8; preview_w * preview_h];
    let mut u_disp = vec![128u8; preview_w * preview_h / 4];
    let mut v_disp = vec![128u8; preview_w * preview_h / 4];

    'running: loop {
        // ---- events (state-dependent): keyboard + mouse ----
        let mut quit = false;
        let mut action: Option<ModalAction> = None;
        for event in event_pump.poll_iter() {
            match event {
                Event::Quit { .. } => quit = true,
                Event::KeyDown { keycode: Some(k), .. } => match modal.as_ref() {
                    Some(Modal::Wifi(_)) => match k {
                        // connecting to an unknown network is destructive:
                        // require an explicit `y`, never a stray Enter
                        Keycode::Y => {
                            action = Some(if backend.can_connect() {
                                ModalAction::Connect
                            } else {
                                ModalAction::Copy
                            })
                        }
                        Keycode::N | Keycode::Escape => action = Some(ModalAction::Skip),
                        Keycode::Q => quit = true,
                        _ => {}
                    },
                    Some(Modal::Content { .. }) => match k {
                        Keycode::C | Keycode::Return => action = Some(ModalAction::Copy),
                        Keycode::N | Keycode::Escape => action = Some(ModalAction::Skip),
                        Keycode::Q => quit = true,
                        _ => {}
                    },
                    None => match k {
                        Keycode::Q | Keycode::Escape => quit = true,
                        _ => {}
                    },
                },
                Event::MouseButtonDown {
                    mouse_btn: sdl2::mouse::MouseButton::Left,
                    x,
                    y,
                    ..
                } => {
                    if let Some(m) = modal.as_ref() {
                        for btn in &modal_ui(m, preview_w, preview_h, backend.can_connect()).buttons {
                            if btn.rect.contains_point((x, y)) {
                                action = Some(btn.action);
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if quit {
            break 'running;
        }

        // ---- apply modal actions (from keys or mouse) ----
        match action {
            Some(ModalAction::Connect) => {
                if let Some(Modal::Wifi(p)) = modal.take() {
                    let open = p.open();
                    ui.panel
                        .log(&format!("connecting to \"{}\"...", p.ssid), panel::DIM);
                    println!("⏳ Connecting to {}...", p.ssid);
                    connecting_ssid = Some(p.ssid.clone());
                    connecting = Some(std::thread::spawn(move || {
                        nmcli_connect(p.ssid, p.password, open)
                    }));
                    status = Status::Connecting;
                }
            }
            Some(ModalAction::Copy) => {
                let to_copy = match modal.take() {
                    Some(Modal::Content { text, .. }) => Some(text),
                    // no network backend: the useful thing to copy is the password
                    Some(Modal::Wifi(p)) => Some(p.password),
                    None => None,
                };
                if let Some(text) = to_copy {
                    match clipboard.set_clipboard_text(&text) {
                        Ok(()) => {
                            ui.panel.log("copied to clipboard", panel::OK);
                            println!("📋 Copied to clipboard");
                            status = Status::Scanning;
                            flash_color = panel::OK;
                            flash_until = frame_count + 5;
                        }
                        Err(e) => {
                            ui.panel
                                .log(&format!("clipboard failed: {e}"), panel::ERR);
                        }
                    }
                }
            }
            Some(ModalAction::Skip) => {
                modal = None;
                status = Status::Declined;
                ui.panel.log("skipped", panel::DIM);
                println!("⏭️  Skipped");
                flash_until = frame_count + 5;
                flash_color = (170, 170, 170, 255);
            }
            None => {}
        }

        // ---- check on the connect thread ----
        if let Some(handle) = connecting.take() {
            if handle.is_finished() {
                match handle
                    .join()
                    .unwrap_or_else(|_| Err("nmcli thread panicked".into()))
                {
                    Ok(true) => {
                        status = Status::Connected;
                        if let Some(ssid) = connecting_ssid.take() {
                            ui.panel.log(&format!("connected to \"{}\"", ssid), panel::OK);
                        }
                        println!("✅ Connected");
                        ui.present(status, Some(panel::OK), None, None);
                        std::thread::sleep(Duration::from_millis(1500));
                        break 'running;
                    }
                    Ok(false) => {
                        status = Status::ConnectFailed;
                        flash_color = panel::ERR;
                        flash_until = frame_count + 15;
                        if let Some(ssid) = connecting_ssid.take() {
                            ui.panel
                                .log(&format!("could not connect to \"{}\"", ssid), panel::ERR);
                        }
                    }
                    Err(e) => {
                        status = Status::ConnectFailed;
                        flash_color = panel::ERR;
                        flash_until = frame_count + 15;
                        ui.panel.log(&format!("connect failed: {e}"), panel::ERR);
                        eprintln!("❌ connect failed: {e}");
                    }
                }
            } else {
                connecting = Some(handle); // still running
            }
        }

        // ---- capture frame ----
        let frame = camera.capture()?;
        frame_count += 1;
        if frame.len() != cam_w * cam_h * 2 {
            bail!(
                "camera sent an unexpected frame size ({} bytes, expected {})",
                frame.len(),
                cam_w * cam_h * 2
            );
        }

        // Full-resolution luma for decoding.
        for i in 0..cam_w * cam_h {
            y_full[i] = frame[i * 2];
        }

        // Downscaled display texture: YUYV (4:2:2) -> IYUV (4:2:0).
        preview_planes_into(
            &frame,
            cam_w,
            cam_h,
            preview_w,
            preview_h,
            &mut y_disp,
            &mut u_disp,
            &mut v_disp,
        );

        ui.camera_tex
            .update_yuv(
                None,
                &y_disp,
                preview_w,
                &u_disp,
                preview_w / 2,
                &v_disp,
                preview_w / 2,
            )
            .unwrap();

        // ---- decode with zbar (the engine CoBang and zbarcam use) ----
        //
        // zbar scans along scan lines with its own internal adaptive
        // thresholding — there is no global "is it black or white"
        // decision, which is what made the rqrr pipeline struggle on
        // phone-screen codes. QR finder patterns that cannot be decoded
        // are still reported, which we use as aiming feedback;
        // `retry_undecoded_regions` re-crops and upscales them inside
        // zedbar, standing in for our old manual zoom retry.
        let mut qr_bbox: Option<[i32; 4]> = None;
        let mut finder_bbox: Option<[i32; 4]> = None;

        let decoding_allowed = modal.is_none() && connecting.is_none();
        let budget_ok = last_decode_cost < Duration::from_millis(50);

        if decoding_allowed && (budget_ok || frame_count.is_multiple_of(2)) {
            let t0 = Instant::now();
            let mut zimg = zedbar::Image::from_gray(&y_full, cam_w as u32, cam_h as u32)
                .context("zedbar rejected the frame")?;
            let result = scanner.scan(&mut zimg);
            last_decode_cost = t0.elapsed();

            if let Some(sym) = result
                .iter()
                .find(|s| s.data_string().is_some() && s.symbol_type() == zedbar::SymbolType::QrCode)
                .or_else(|| result.iter().find(|s| s.data_string().is_some()))
            {
                let content = sym
                    .data_string()
                    .unwrap_or_default()
                    .trim_end()
                    .to_string();
                let kind = format!("{:?}", sym.symbol_type());
                if let Some(b) = sym.bounds() {
                    qr_bbox = Some([
                        b.x,
                        b.y,
                        b.x + b.width as i32,
                        b.y + b.height as i32,
                    ]);
                }
                if content != last_decoded {
                    last_decoded = content.clone();
                    flash_color = panel::OK;
                    flash_until = frame_count + 10;
                    let shown = redacted(&content);
                    ui.panel.log(
                        &format!("[{:04}] decoded ({}): {}", frame_count, kind, shown),
                        panel::DATA,
                    );
                    println!("\n🎯 QR Code detected and decoded!");
                    println!("Raw content: {}\n", shown);

                    match parse_wifi_string(&content) {
                        Some((ssid, password, security, hidden)) => {
                            modal = Some(Modal::Wifi(Pending {
                                ssid: ssid.clone(),
                                password,
                                security,
                                hidden,
                            }));
                            status = if backend.can_connect() {
                                Status::Confirming
                            } else {
                                Status::WifiCopyOnly
                            };
                            ui.panel.log(
                                &format!("connect to \"{}\"? y/n in the window", ssid),
                                panel::WARN,
                            );
                        }
                        None => {
                            modal = Some(Modal::Content {
                                text: content.clone(),
                                kind,
                            });
                            status = Status::CopyConfirm;
                            ui.panel.log(
                                "non-wifi content: c to copy, n to skip",
                                panel::WARN,
                            );
                        }
                    }
                }
            } else if !result.finder_regions().is_empty() {
                // QR-like pattern seen but not readable yet — aiming feedback
                if let Some(r) = result.finder_regions().first() {
                    finder_bbox = Some([
                        r.x as i32,
                        r.y as i32,
                        r.x as i32 + r.width as i32,
                        r.y as i32 + r.height as i32,
                    ]);
                }
                status = Status::Failed;
                flash_color = panel::WARN;
                flash_until = frame_count + 5;
                if frame_count - last_fail.1 > 30 {
                    let (mean, sd) = brightness_stats(&y_full);
                    let hint = if mean > 200.0 {
                        " | very bright: lower the phone screen brightness"
                    } else if sd < 20.0 {
                        " | low contrast: raise phone brightness"
                    } else {
                        ""
                    };
                    last_fail = (String::new(), frame_count);
                    ui.panel.log(
                        &format!("[{:04}] qr found, not readable yet{}", frame_count, hint),
                        panel::ERR,
                    );
                }
            } else {
                // no code in view at all: forget the last decode so the same
                // code can prompt again after being skipped or re-shown
                last_decoded.clear();
                if flash_until <= frame_count {
                    status = Status::Scanning;
                }
            }
        }

        // display-space bounding box for the overlay (decoded code wins
        // over the mere finder-pattern hint)
        let scale = preview_w as f32 / cam_w as f32;
        let disp_bbox: Option<[i32; 4]> = (qr_bbox.or(finder_bbox)).map(|[x0, y0, x1, y1]| {
            let pad = (10.0 * scale) as i32;
            [
                ((x0 as f32 * scale) as i32 - pad).max(0),
                ((y0 as f32 * scale) as i32 - pad).max(0),
                (((x1 + 1) as f32 * scale) as i32 + pad).min(preview_w as i32),
                (((y1 + 1) as f32 * scale) as i32 + pad).min(preview_h as i32),
            ]
        });

        let flashing = flash_until > frame_count;
        let modal_layout = modal
            .as_ref()
            .map(|m| modal_ui(m, preview_w, preview_h, backend.can_connect()));
        ui.present(
            status,
            flashing.then_some(flash_color),
            disp_bbox,
            modal_layout.as_ref(),
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use synth::{render_qr_frame, scan_frame};

    /// Injects a synthetic frame into the decode path — exercises the exact
    /// zedbar scanner config as live scanning, without camera hardware.
    #[test]
    fn decodes_wifi_payload_from_synthetic_frame() {
        let text = "WIFI:T:WPA;S:TestNet;P:hunter2;;";
        let (frame, dim) = render_qr_frame(text, 8, 4, false);
        let found = scan_frame(&frame, dim, dim);
        assert_eq!(found, vec![text]);

        // and the parsed credentials round-trip
        let (ssid, pass, sec, hidden) = parse_wifi_string(&found[0]).unwrap();
        assert_eq!(ssid, "TestNet");
        assert_eq!(pass, "hunter2");
        assert_eq!(sec, "WPA");
        assert!(!hidden);
    }

    #[test]
    fn decodes_inverted_dark_mode_frame() {
        // Android shows inverted (white-on-black) QR codes in dark theme
        let text = "WIFI:T:WPA;S:DarkMode;P:n3ght;;";
        let (frame, dim) = render_qr_frame(text, 8, 4, true);
        let found = scan_frame(&frame, dim, dim);
        assert_eq!(found, vec![text]);
        assert_eq!(parse_wifi_string(&found[0]).unwrap().0, "DarkMode");
    }

    #[test]
    fn decodes_url_payload_but_does_not_connect() {
        let text = "https://github.com/jcbevns/qrcodie";
        let (frame, dim) = render_qr_frame(text, 8, 4, false);
        let found = scan_frame(&frame, dim, dim);
        assert_eq!(found, vec![text]);
        // non-Wi-Fi content must never produce credentials
        assert!(parse_wifi_string(&found[0]).is_none());
    }

    #[test]
    fn backend_capability_matches_variant() {
        assert!(Backend::Nmcli.can_connect());
        assert!(!Backend::None.can_connect());
    }

    #[test]
    fn which_returns_none_for_missing_program() {
        assert!(which("qrcodie-definitely-not-a-real-program").is_none());
    }

    #[test]
    fn redacts_wifi_passwords_for_logs() {
        let shown = redacted("WIFI:T:WPA;S:HomeNet;P:hunter2;;");
        assert!(!shown.contains("hunter2"), "password leaked: {shown}");
        assert!(shown.contains("HomeNet"));
        // non-wifi content passes through untouched
        assert_eq!(redacted("https://example.com"), "https://example.com");
    }

    #[test]
    fn parses_standard_payload() {
        let (ssid, pass, sec, hidden) =
            parse_wifi_string("WIFI:T:WPA;S:HomeNet;P:secret123;;").unwrap();
        assert_eq!(ssid, "HomeNet");
        assert_eq!(pass, "secret123");
        assert_eq!(sec, "WPA");
        assert!(!hidden);
    }

    #[test]
    fn parses_escaped_characters() {
        // Android escapes \, ; : with a backslash.
        // Payload: WIFI:T:WPA;S:My\:Net;P:p@ss\;word\,x;;
        let (ssid, pass, _, _) =
            parse_wifi_string("WIFI:T:WPA;S:My\\:Net;P:p@ss\\;word\\,x;;").unwrap();
        assert_eq!(ssid, "My:Net");
        assert_eq!(pass, "p@ss;word,x");
    }

    #[test]
    fn parses_open_network() {
        let (ssid, pass, sec, _) = parse_wifi_string("WIFI:T:nopass;S:CoffeeShop;;").unwrap();
        assert_eq!(ssid, "CoffeeShop");
        assert_eq!(pass, "");
        assert_eq!(sec, "nopass");
    }

    #[test]
    fn parses_hidden_flag() {
        let (_, _, _, hidden) = parse_wifi_string("WIFI:T:WPA;S:Net;P:x;H:true;;").unwrap();
        assert!(hidden);
    }

    #[test]
    fn rejects_non_wifi_payload() {
        assert!(parse_wifi_string("https://example.com").is_none());
        assert!(parse_wifi_string("WIFI:;S:;;").is_none()); // empty SSID
    }
}
