use anyhow::{bail, Result};
use rscam::{Camera, Config};
use sdl2::event::Event;
use sdl2::keyboard::Keycode;
use sdl2::messagebox::{show_simple_message_box, MessageBoxFlag};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, Texture};
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod binarize;
mod font;
mod panel;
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

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Scanning,
    Failed,
    NotWifi,
    Confirming,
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
            Status::NotWifi => "NOT A WIFI CODE",
            Status::Confirming => "CONNECT TO WIFI? Y/N",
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
            Status::NotWifi => panel::DATA,
            Status::Confirming => panel::ACCENT,
            Status::Connecting => panel::DATA,
            Status::Declined => (170, 170, 170, 255),
        }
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

    fn dialog_lines(&self) -> Vec<(String, Rgba)> {
        vec![
            ("WI-FI NETWORK".to_string(), panel::DIM),
            (format!("SSID: {}", self.ssid), (240, 240, 245, 255)),
            (
                format!(
                    "PASSWORD: {}",
                    if self.open() { "(open network)" } else { &self.password }
                ),
                panel::DATA,
            ),
            (
                format!(
                    "SECURITY: {}",
                    if self.security.is_empty() { "auto" } else { &self.security }
                ),
                panel::DATA,
            ),
            (if self.hidden { "(hidden network)" } else { "" }.to_string(), panel::DIM),
            (String::new(), panel::DIM),
            ("Y: CONNECT      N: SKIP".to_string(), panel::WARN),
        ]
    }
}

/// Run nmcli (meant for a worker thread so the window keeps refreshing).
/// Ok(true) = connected. Err(msg) = nmcli reported a failure.
fn nmcli_connect(ssid: String, password: String, open: bool) -> Result<bool, String> {
    let mut cmd = Command::new("nmcli");
    cmd.args(["device", "wifi", "connect", &ssid]);
    if !open {
        cmd.args(["password", &password]);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run nmcli: {e}"))?;
    if output.status.success() {
        Ok(true)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Window + overlay renderer. Owns everything that draws.
struct Ui<'a> {
    canvas: Canvas<sdl2::video::Window>,
    camera_tex: Texture<'a>,
    debug_tex: Texture<'a>,
    panel: Panel<'a>,
    preview_w: usize,
    preview_h: usize,
}

impl<'a> Ui<'a> {
    /// Draw one frame: camera preview, panel, overlay effects.
    fn present(
        &mut self,
        status: Status,
        flash: Option<Rgba>,
        qr_bbox: Option<[i32; 4]>,
        dialog: Option<&[(String, Rgba)]>,
        show_debug: bool,
        debug_label: &str,
    ) {
        self.panel.sync();
        let c = &mut self.canvas;

        c.clear();

        // camera preview (left) and panel (right)
        let cam_src: &Texture<'a> = if show_debug {
            &self.debug_tex
        } else {
            &self.camera_tex
        };
        c.copy(
            cam_src,
            None,
            Rect::new(0, 0, self.preview_w as u32, self.preview_h as u32),
        )
        .unwrap();
        c.copy(
            self.panel.texture(),
            None,
            Rect::new(
                self.preview_w as i32,
                0,
                PANEL_W as u32,
                self.preview_h as u32,
            ),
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

        if show_debug {
            c.set_draw_color(Color::RGBA(8, 9, 12, 170));
            let dw = (font::text_width(debug_label) + 12) as u32;
            let _ = c.fill_rect(Rect::new(10, 10 + ph as i32 + 6, dw, 19));
            c.set_draw_color(Color::RGBA(200, 200, 210, 255));
            draw_text(c, 16, 10 + ph as i32 + 12, debug_label);
        }

        // confirmation dialog
        if let Some(lines) = dialog {
            draw_dialog(c, lines, self.preview_w, self.preview_h);
        }

        c.present();
    }
}

/// Corner brackets for a rectangle given as (x0, y0, x1, y1), inward.
fn draw_brackets(
    c: &mut Canvas<sdl2::video::Window>,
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

/// Centered confirmation dialog box.
fn draw_dialog(
    c: &mut Canvas<sdl2::video::Window>,
    lines: &[(String, Rgba)],
    area_w: usize,
    area_h: usize,
) {
    let line_h = 14;
    let max_w = lines
        .iter()
        .map(|(s, _)| font::text_width(s))
        .max()
        .unwrap_or(0) as i32;
    let box_w = max_w + 28;
    let box_h = (lines.len() * line_h + 18) as i32;
    let bx = (area_w as i32 - box_w) / 2;
    let by = (area_h as i32 - box_h) / 2;

    c.set_blend_mode(BlendMode::Blend);
    c.set_draw_color(Color::RGBA(10, 11, 16, 230));
    let _ = c.fill_rect(Rect::new(bx, by, box_w as u32, box_h as u32));
    c.set_draw_color(Color::RGBA(150, 120, 255, 255));
    for r in border_rects(bx, by, box_w, box_h, 2) {
        let _ = c.fill_rect(r);
    }

    for (i, (line, color)) in lines.iter().enumerate() {
        let (r, g, b, a) = *color;
        c.set_draw_color(Color::RGBA(r, g, b, a));
        draw_text(c, bx + 14, by + 10 + (i * line_h) as i32, line);
    }
}

/// Draw a string with the embedded bitmap font onto the canvas.
fn draw_text(c: &mut Canvas<sdl2::video::Window>, x0: i32, y0: i32, s: &str) {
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

fn print_usage() {
    println!(
        "qrcodie — decode a Wi-Fi QR code with your webcam

Usage: qrcodie [DEVICE]

  DEVICE  camera device (default: /dev/video0)

Keys: y/n confirm at the prompt, d toggles the decoder's view,
q quits. Everything happens in the window — no terminal needed.
Exits after a successful connect."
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
    let debug_tex = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, cam_w as u32, cam_h as u32)
        .unwrap();

    let mut panel = Panel::new(&texture_creator, PANEL_W, win_h);
    panel.log(
        &format!("camera: {device} ({cam_w}x{cam_h} @{fps}fps)"),
        panel::DIM,
    );
    panel.log("show a wifi QR code to the camera", panel::DIM);
    panel.log("d: decoder view, q: quit", panel::DIM);

    let mut ui = Ui {
        canvas,
        camera_tex,
        debug_tex,
        panel,
        preview_w,
        preview_h,
    };
    ui.present(Status::Scanning, None, None, None, false, "");

    let mut event_pump = sdl.event_pump().unwrap();
    let mut last_decoded = String::new();
    let mut frame_count: u64 = 1;
    let mut status = Status::Scanning;
    let mut flash_until: u64 = 0;
    let mut flash_color: Rgba = panel::OK;
    let mut last_fail: (String, u64) = (String::new(), 0);
    let mut pending: Option<Pending> = None;
    let mut connecting: Option<JoinHandle<Result<bool, String>>> = None;
    let mut connecting_ssid: Option<String> = None;
    let mut last_decode_cost = Duration::ZERO;
    let mut pref_strategy = 0usize;
    let mut debug_view = false;
    let mut debug_label = "local";

    // Reusable frame buffers
    let mut y_full = vec![0u8; cam_w * cam_h];
    let mut y_disp = vec![0u8; preview_w * preview_h];
    let mut u_disp = vec![128u8; preview_w * preview_h / 4];
    let mut v_disp = vec![128u8; preview_w * preview_h / 4];
    let mut local_b = binarize::LocalBinarizer::new(cam_w, cam_h, 45, 88);
    let mut otsu_bm = vec![0u8; cam_w * cam_h];
    let mut debug_y = vec![128u8; cam_w * cam_h];
    let debug_uv = vec![128u8; cam_w * cam_h / 4];

    'running: loop {
        // ---- events (state-dependent) ----
        let mut quit = false;
        for event in event_pump.poll_iter() {
            match event {
                Event::Quit { .. } => quit = true,
                Event::KeyDown { keycode: Some(k), .. } => match k {
                    Keycode::Q => quit = true,
                    Keycode::D => {
                        debug_view = !debug_view;
                        ui.panel.log(
                            &format!("decoder view: {}", if debug_view { "on" } else { "off" }),
                            panel::DIM,
                        );
                    }
                    // while confirming, Esc cancels the dialog instead of quitting
                    Keycode::Escape if pending.is_some() => {
                        pending = None;
                        ui.panel.log("skipped", panel::DIM);
                        println!("⏭️  Skipped connection");
                        status = Status::Declined;
                        flash_until = frame_count + 5;
                        flash_color = (170, 170, 170, 255);
                    }
                    Keycode::Escape => quit = true,
                    Keycode::N if pending.is_some() => {
                        pending = None;
                        ui.panel.log("skipped", panel::DIM);
                        println!("⏭️  Skipped connection");
                        status = Status::Declined;
                        flash_until = frame_count + 5;
                        flash_color = (170, 170, 170, 255);
                    }
                    Keycode::Y | Keycode::Return if pending.is_some() => {
                        let p = pending.take().unwrap();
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
                    _ => {}
                },
                _ => {}
            }
        }
        if quit {
            break 'running;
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
                        ui.present(status, Some(panel::OK), None, None, debug_view, debug_label);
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
        let sx = cam_w / preview_w; // 2 or 1
        let sy = cam_h / preview_h; // 2 or 1
        for yd in 0..preview_h {
            let src_row = (yd * sy * cam_w) * 2;
            for xd in 0..preview_w {
                y_disp[yd * preview_w + xd] = frame[src_row + xd * sx * 2];
            }
        }
        for cy in 0..preview_h / 2 {
            for cx in 0..preview_w / 2 {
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
                u_disp[cy * (preview_w / 2) + cx] = (u / n) as u8;
                v_disp[cy * (preview_w / 2) + cx] = (v / n) as u8;
            }
        }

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

        // ---- decode pipeline ----
        //
        // When a grid is found but decode fails, the usual culprit is
        // binarization. So we keep several opinions and try them in order,
        // remembering the last one that worked. If everything fails, a
        // zoomed-in retry on the detected region gives small codes another
        // chance. Press `d` to see exactly what the decoder sees.
        let mut decoded: Option<(String, &'static str)> = None;
        let mut grids_found = false;
        let mut img_bbox: Option<[i32; 4]> = None;
        let mut last_err: Option<String> = None;
        let t0 = Instant::now();

        macro_rules! decode_grids {
            ($grids:expr, $name:expr) => {
                for grid in ($grids) {
                    match grid.decode() {
                        Ok((_, content)) => {
                            if content == last_decoded {
                                continue;
                            }
                            last_decoded = content.clone();
                            decoded = Some((content, $name));
                            break;
                        }
                        Err(e) => {
                            last_err = Some(format!("{:?}", e));
                        }
                    }
                }
            };
        }

        let names: [&'static str; 3] = ["local", "rqrr", "otsu"];
        let order = [
            pref_strategy,
            (pref_strategy + 1) % 3,
            (pref_strategy + 2) % 3,
        ];

        let decoding_allowed = pending.is_none() && connecting.is_none();
        let budget_ok = last_decode_cost < Duration::from_millis(50);

        if decoding_allowed && (budget_ok || frame_count.is_multiple_of(2)) {
            'strategies: for &s in &order {
                let prepared = match s {
                    0 => {
                        local_b.binarize(&y_full);
                        debug_y.copy_from_slice(local_b.bitmap());
                        debug_label = "local";
                        rqrr::PreparedImage::prepare_from_bitmap(cam_w, cam_h, |x, y| {
                            local_b.bitmap()[y * cam_w + x] != 0
                        })
                    }
                    1 => {
                        debug_label = "rqrr";
                        rqrr::PreparedImage::prepare_from_greyscale(cam_w, cam_h, |x, y| {
                            y_full[y * cam_w + x]
                        })
                    }
                    _ => {
                        let t = binarize::otsu_threshold(&y_full);
                        for (i, &v) in y_full.iter().enumerate() {
                            otsu_bm[i] = if v <= t { 255 } else { 0 };
                        }
                        debug_y.copy_from_slice(&otsu_bm);
                        debug_label = "otsu";
                        rqrr::PreparedImage::prepare_from_bitmap(cam_w, cam_h, |x, y| {
                            otsu_bm[y * cam_w + x] != 0
                        })
                    }
                };
                let mut prepared = prepared;
                let grids = prepared.detect_grids();
                if let Some(g) = grids.first() {
                    grids_found = true;
                    let mut bbox = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
                    for p in g.bounds.iter() {
                        bbox[0] = bbox[0].min(p.x);
                        bbox[1] = bbox[1].min(p.y);
                        bbox[2] = bbox[2].max(p.x);
                        bbox[3] = bbox[3].max(p.y);
                    }
                    img_bbox = Some(bbox);
                }
                decode_grids!(grids, names[s]);
                if decoded.is_some() {
                    pref_strategy = s;
                    break 'strategies;
                }
            }

            // Zoomed retry on the detected region — rescues small codes.
            if decoded.is_none() && grids_found {
                if let Some([bx0, by0, bx1, by1]) = img_bbox {
                    let mw = (bx1 - bx0) / 4 + 20;
                    let mh = (by1 - by0) / 4 + 20;
                    let x0 = (bx0 - mw).max(0) as usize;
                    let y0 = (by0 - mh).max(0) as usize;
                    let x1 = (bx1 + mw).min(cam_w as i32) as usize;
                    let y1 = (by1 + mh).min(cam_h as i32) as usize;
                    let (cw0, ch0) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
                    if cw0 > 10 && ch0 > 10 {
                        let f = ((500.0 / cw0.max(ch0) as f32) as usize).clamp(1, 4);
                        let (zw, zh) = (cw0 * f, ch0 * f);
                        let mut zluma = vec![0u8; zw * zh];
                        for y in 0..zh {
                            let sy0 = y0 + y / f;
                            for x in 0..zw {
                                zluma[y * zw + x] = y_full[sy0 * cam_w + x0 + x / f];
                            }
                        }
                        let mut zb = binarize::LocalBinarizer::new(zw, zh, 21, 88);
                        zb.binarize(&zluma);
                        let prepared = rqrr::PreparedImage::prepare_from_bitmap(zw, zh, |x, y| {
                            zb.bitmap()[y * zw + x] != 0
                        });
                        let mut prepared = prepared;
                        let grids = prepared.detect_grids();
                        decode_grids!(grids, "zoom");
                        if decoded.is_some() {
                            pref_strategy = 0;
                        }
                    }
                }
            }
            last_decode_cost = t0.elapsed();

            if let Some((content, strat)) = decoded {
                flash_color = panel::OK;
                flash_until = frame_count + 10;
                ui.panel.log(
                    &format!("[{:04}] decoded ({strat}): {}", frame_count, content),
                    panel::DATA,
                );
                println!("\n🎯 QR Code detected and decoded!");
                println!("Raw content: {}\n", content);

                match parse_wifi_string(&content) {
                    Some((ssid, password, security, hidden)) => {
                        pending = Some(Pending {
                            ssid,
                            password,
                            security,
                            hidden,
                        });
                        status = Status::Confirming;
                        ui.panel.log(
                            &format!(
                                "connect to \"{}\"? y/n in the window",
                                pending.as_ref().unwrap().ssid
                            ),
                            panel::WARN,
                        );
                    }
                    None => {
                        status = Status::NotWifi;
                        ui.panel.log("not a wifi code", panel::WARN);
                        println!("📄 Not a Wi-Fi QR code — continuing to scan...\n");
                    }
                }
            } else if grids_found {
                status = Status::Failed;
                flash_color = panel::ERR;
                flash_until = frame_count + 5;
                // one throttled log line with a hint if the image itself is bad
                if frame_count - last_fail.1 > 30 {
                    let (mean, sd) = binarize::brightness_stats(&y_full);
                    let hint = if mean > 200.0 {
                        " | very bright: lower the phone screen brightness"
                    } else if sd < 20.0 {
                        " | low contrast: raise phone brightness"
                    } else {
                        ""
                    };
                    let err = last_err.unwrap_or_else(|| "no grids".to_string());
                    last_fail = (err.clone(), frame_count);
                    ui.panel.log(
                        &format!(
                            "[{:04}] decode failed{}: {}",
                            frame_count, hint, err
                        ),
                        panel::ERR,
                    );
                }
            } else if flash_until <= frame_count {
                status = Status::Scanning;
            }
        }

        // debug texture: the decoder's own view
        if debug_view {
            ui.debug_tex
                .update_yuv(
                    None,
                    &debug_y,
                    cam_w,
                    &debug_uv,
                    cam_w / 2,
                    &debug_uv,
                    cam_w / 2,
                )
                .unwrap();
        }

        // display-space bounding box for the overlay
        let scale = preview_w as f32 / cam_w as f32;
        let disp_bbox: Option<[i32; 4]> = img_bbox.map(|[x0, y0, x1, y1]| {
            let pad = (10.0 * scale) as i32;
            [
                ((x0 as f32 * scale) as i32 - pad).max(0),
                ((y0 as f32 * scale) as i32 - pad).max(0),
                (((x1 + 1) as f32 * scale) as i32 + pad).min(preview_w as i32),
                (((y1 + 1) as f32 * scale) as i32 + pad).min(preview_h as i32),
            ]
        });

        let flashing = flash_until > frame_count;
        ui.present(
            status,
            flashing.then_some(flash_color),
            disp_bbox,
            pending.as_ref().map(|p| p.dialog_lines()).as_deref(),
            debug_view,
            debug_label,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
