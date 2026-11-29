use anyhow::{bail, Context, Result};
use rscam::{Camera, Config};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, Texture};
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;

mod font;
mod panel;
use panel::Panel;

const CAM_W: usize = 640;
const CAM_H: usize = 480;
const PANEL_W: usize = 320;
const WIN_W: usize = CAM_W + PANEL_W;
const WIN_H: usize = CAM_H;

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

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Scanning,
    Locked,
    Failed,
    NotWifi,
    Confirming,
    Connected,
    ConnectFailed,
    Declined,
}

impl Status {
    fn text(self) -> &'static str {
        match self {
            Status::Scanning => "SCANNING",
            Status::Locked => "QR FOUND - DECODING",
            Status::Failed => "DECODE FAILED - HOLD STILL",
            Status::NotWifi => "NOT A WIFI CODE",
            Status::Confirming => "CHECK TERMINAL: CONNECT? Y/N",
            Status::Connected => "CONNECTED",
            Status::ConnectFailed => "CONNECT FAILED",
            Status::Declined => "SKIPPED",
        }
    }

    fn color(self) -> Rgba {
        match self {
            Status::Scanning => (180, 190, 210, 255),
            Status::Locked => panel::WARN,
            Status::Failed | Status::ConnectFailed => panel::ERR,
            Status::Connected => panel::OK,
            Status::NotWifi => panel::DATA,
            Status::Confirming => panel::ACCENT,
            Status::Declined => (170, 170, 170, 255),
        }
    }
}

/// Window + overlay renderer. Owns everything that draws.
struct Ui<'a> {
    canvas: Canvas<sdl2::video::Window>,
    camera_tex: Texture<'a>,
    panel: Panel<'a>,
}

impl<'a> Ui<'a> {
    /// Draw one frame: camera preview, panel, overlay effects.
    fn present(
        &mut self,
        status: Status,
        flash: Option<Rgba>,
        qr_bbox: Option<[i32; 4]>,
    ) {
        self.panel.sync();
        let c = &mut self.canvas;

        c.clear();

        // camera preview (left) and panel (right)
        c.copy(&self.camera_tex, None, Rect::new(0, 0, CAM_W as u32, CAM_H as u32))
            .unwrap();
        c.copy(
            self.panel.texture(),
            None,
            Rect::new(CAM_W as i32, 0, PANEL_W as u32, CAM_H as u32),
        )
        .unwrap();

        // dim scanner brackets at the frame corners
        c.set_draw_color(Color::RGBA(70, 80, 100, 255));
        draw_brackets(c, 12, 12, CAM_W as i32 - 12, CAM_H as i32 - 12, 26, 3);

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
            for rect in border_rects(0, 0, CAM_W as i32, CAM_H as i32, 6) {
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

        c.present();
    }
}

/// Corner brackets for a rectangle given as (x0, y0, x1, y1), inside-out.
fn draw_brackets(c: &mut Canvas<sdl2::video::Window>, x0: i32, y0: i32, x1: i32, y1: i32, arm: i32, thick: i32) {
    let a = arm;
    let t = thick;
    let rects = [
        // top-left
        Rect::new(x0, y0, a as u32, t as u32),
        Rect::new(x0, y0, t as u32, a as u32),
        // top-right
        Rect::new(x1 - a, y0, a as u32, t as u32),
        Rect::new(x1 - t, y0, t as u32, a as u32),
        // bottom-left
        Rect::new(x0, y1 - t, a as u32, t as u32),
        Rect::new(x0, y1 - a, t as u32, a as u32),
        // bottom-right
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
                let _ = c.fill_rect(Rect::new(x + rs, y, (font::GLYPH_W as i32 - rs) as u32, 1));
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

Keys: q / Esc quits. After a successful connect the app exits."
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

    println!("qrcodie — point your camera at a Wi-Fi QR code");
    println!("Tips: keep the code clear, well-lit, and filling the brackets\n");

    // Initialize SDL2
    let sdl = sdl2::init().unwrap();
    let video = sdl.video().unwrap();

    let window = video
        .window(
            "qrcodie — scan a Wi-Fi QR code",
            WIN_W as u32,
            WIN_H as u32,
        )
        .position_centered()
        .build()
        .unwrap();

    let mut canvas = window.into_canvas().build().unwrap();
    canvas.set_blend_mode(BlendMode::Blend);
    let texture_creator = canvas.texture_creator();

    let camera_tex = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, CAM_W as u32, CAM_H as u32)
        .unwrap();

    let mut panel = Panel::new(&texture_creator, PANEL_W, CAM_H);
    panel.log("starting scanner...", panel::DIM);

    let mut ui = Ui {
        canvas,
        camera_tex,
        panel,
    };

    // Initialize camera
    let mut camera = match Camera::new(&device) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("❌ Failed to open {}: {}", device, e);
            eprintln!("💡 Devices found: {}", list_video_devices().join(", "));
            bail!("could not open camera {}", device);
        }
    };

    let camera_start = camera.start(&Config {
        interval: (1, 30),
        resolution: (CAM_W as u32, CAM_H as u32),
        format: b"YUYV",
        ..Default::default()
    });

    if let Err(e) = camera_start {
        eprintln!("❌ Failed to start camera stream: {}", e);
        eprintln!("💡 Camera may be in use by another application");
        bail!("could not start camera stream on {}", device);
    }

    ui.panel.log(&format!("camera: {} ({}x{})", device, CAM_W, CAM_H), panel::DIM);
    ui.present(Status::Scanning, None, None);

    let mut last_decoded = String::new();
    let mut event_pump = sdl.event_pump().unwrap();
    let mut frame_count: u64 = 1;
    let mut status = Status::Scanning;
    let mut flash_until: u64 = 0;
    let mut flash_color: Rgba = panel::OK;
    let mut last_fail: (String, u64) = (String::new(), 0);

    'running: loop {
        // Handle events
        for event in event_pump.poll_iter() {
            match event {
                sdl2::event::Event::Quit { .. } => break 'running,
                sdl2::event::Event::KeyDown { keycode: Some(k), .. }
                    if k == sdl2::keyboard::Keycode::Escape
                        || k == sdl2::keyboard::Keycode::Q =>
                {
                    break 'running
                }
                _ => {}
            }
        }

        // Capture frame
        let frame = camera.capture()?;
        frame_count += 1;

        // Luma plane: YUYV stores Y for every pixel at even byte offsets.
        let mut y_plane = vec![0u8; CAM_W * CAM_H];
        for i in 0..CAM_W * CAM_H {
            y_plane[i] = frame[i * 2];
        }

        // Chroma planes: YUYV is 4:2:2 (one U/V pair per two horizontal pixels);
        // IYUV wants 4:2:0, so average vertically adjacent pairs.
        let mut u_plane = vec![128u8; CAM_W * CAM_H / 4];
        let mut v_plane = vec![128u8; CAM_W * CAM_H / 4];
        for cy in 0..CAM_H / 2 {
            for cx in 0..CAM_W / 2 {
                let top = (cy * CAM_W + cx * 2) * 2;
                let bot = top + CAM_W * 2;
                u_plane[cy * (CAM_W / 2) + cx] =
                    ((frame[top + 1] as u16 + frame[bot + 1] as u16) / 2) as u8;
                v_plane[cy * (CAM_W / 2) + cx] =
                    ((frame[top + 3] as u16 + frame[bot + 3] as u16) / 2) as u8;
            }
        }

        ui.camera_tex
            .update_yuv(None, &y_plane, CAM_W, &u_plane, CAM_W / 2, &v_plane, CAM_W / 2)
            .unwrap();

        // Decode with rqrr's built-in adaptive thresholding — far more robust
        // in uneven lighting than a single global threshold.
        let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(CAM_W, CAM_H, |x, y| {
            y_plane[y * CAM_W + x]
        });
        let grids = prepared.detect_grids();

        let qr_bbox: Option<[i32; 4]> = grids.first().map(|g| {
            let mut bbox = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
            for p in g.bounds.iter() {
                bbox[0] = bbox[0].min((p.x - 8).max(0));
                bbox[1] = bbox[1].min((p.y - 8).max(0));
                bbox[2] = bbox[2].max((p.x + 8).min(CAM_W as i32));
                bbox[3] = bbox[3].max((p.y + 8).min(CAM_H as i32));
            }
            bbox
        });

        // A transient flash keeps its status visible for a while
        let flashing = flash_until > frame_count;
        if !flashing {
            status = if grids.is_empty() {
                Status::Scanning
            } else {
                Status::Locked
            };
        }

        let mut do_connect: Option<(String, String, String, bool)> = None;

        for grid in grids {
            match grid.decode() {
                Ok((_, content)) => {
                    if content == last_decoded {
                        continue;
                    }

                    last_decoded = content.clone();
                    flash_color = panel::OK;
                    flash_until = frame_count + 30;
                    ui.panel
                        .log(&format!("[{:04}] decoded: {}", frame_count, content), panel::DATA);
                    println!("\n🎯 QR Code detected and decoded!");
                    println!("Raw content: {}\n", content);

                    match parse_wifi_string(&content) {
                        Some((ssid, password, security, hidden)) => {
                            ui.panel.log(
                                &format!(
                                    "connect to \"{}\"? answer y/n in the terminal",
                                    ssid
                                ),
                                panel::WARN,
                            );
                            status = Status::Confirming;
                            do_connect = Some((ssid, password, security, hidden));
                        }
                        None => {
                            status = Status::NotWifi;
                            ui.panel.log("not a wifi code", panel::WARN);
                            println!("📄 Not a Wi-Fi QR code — continuing to scan...\n");
                        }
                    }
                    break;
                }
                Err(e) => {
                    // only flash/log each distinct failure (repeats every frame otherwise)
                    let msg = format!("{:?}", e);
                    if last_fail.0 != msg || frame_count - last_fail.1 > 30 {
                        last_fail = (msg.clone(), frame_count);
                        status = Status::Failed;
                        flash_color = panel::ERR;
                        flash_until = frame_count + 20;
                        ui.panel.log(
                            &format!("[{:04}] decode failed: {}", frame_count, msg),
                            panel::ERR,
                        );
                    }
                }
            }
        }

        ui.present(status, flashing.then_some(flash_color), qr_bbox);

        // Connect flow runs after the frame is on screen, so the user can see
        // the "check terminal" status while the prompt blocks.
        if let Some((ssid, password, security, hidden)) = do_connect {
            match connect_to_wifi(&ssid, &password, &security, hidden) {
                Ok(true) => {
                    status = Status::Connected;
                    ui.panel.log(&format!("connected to \"{}\"", ssid), panel::OK);
                    ui.panel.log("exiting...", panel::DIM);
                    ui.present(status, Some(panel::OK), qr_bbox);
                    println!("\n👋 Done — exiting.");
                    std::thread::sleep(std::time::Duration::from_millis(1200));
                    break 'running;
                }
                Ok(false) => {
                    status = Status::Declined;
                    ui.panel.log("skipped", panel::DIM);
                    println!("\nContinuing to scan...\n");
                }
                Err(e) => {
                    status = Status::ConnectFailed;
                    ui.panel.log(&format!("connect failed: {e}"), panel::ERR);
                    eprintln!("❌ {e:#}");
                }
            }
        }
    }

    Ok(())
}

/// Prompt and connect. Returns `Ok(true)` when the connection succeeded.
fn connect_to_wifi(ssid: &str, password: &str, security: &str, hidden: bool) -> Result<bool> {
    let open = password.is_empty() || security == "nopass";

    println!("\n╔════════════════════════════════════════════╗");
    println!("║  Wi-Fi Network Detected                    ║");
    println!("╠════════════════════════════════════════════╣");
    println!("║  SSID:     {:<30} ║", ssid);
    println!(
        "║  Password: {:<30} ║",
        if open { "<open network>" } else { password }
    );
    println!(
        "║  Security: {:<30} ║",
        if security.is_empty() { "auto" } else { security }
    );
    println!(
        "║  {:<42} ║",
        if hidden { "(hidden network)" } else { "" }
    );
    println!("╚════════════════════════════════════════════╝");

    print!("Connect to this network? [Y/n]: ");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();

    let mut input = String::new();
    let read = std::io::stdin().read_line(&mut input).unwrap_or(0);
    let answer = input.trim().to_lowercase();
    // EOF (no terminal attached) counts as "no" so we don't auto-connect blindly.
    if read == 0 {
        println!("⏭️  No terminal input — skipped connection");
        return Ok(false);
    }
    if !(answer.is_empty() || answer == "y" || answer == "yes") {
        println!("⏭️  Skipped connection");
        return Ok(false);
    }

    println!("\n⏳ Connecting to {}...", ssid);

    let mut cmd = Command::new("nmcli");
    cmd.args(["device", "wifi", "connect", ssid]);
    if !open {
        cmd.args(["password", password]);
    }
    let output = cmd
        .output()
        .context("Failed to execute nmcli (is NetworkManager installed?)")?;

    if output.status.success() {
        println!("✅ Successfully connected to {}", ssid);
        Ok(true)
    } else {
        eprintln!(
            "❌ Failed to connect: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(false)
    }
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
        let (ssid, pass, sec, _) =
            parse_wifi_string("WIFI:T:nopass;S:CoffeeShop;;").unwrap();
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
