use anyhow::{bail, Context, Result};
use rscam::{Camera, Config};
use sdl2::pixels::PixelFormatEnum;
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;

const WIDTH: usize = 640;
const HEIGHT: usize = 480;

fn ensure_xdg_runtime_dir() {
    if std::env::var("XDG_RUNTIME_DIR").is_err() {
        let uid = unsafe { libc::geteuid() };
        let dir = format!("/run/user/{}", uid);
        if !std::path::Path::new(&dir).exists() {
            let _ = std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir);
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

/// Prompt and connect. Returns `true` when the connection succeeded.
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
    println!("Tips: keep the code clear, well-lit, and filling most of the frame\n");

    // Initialize SDL2
    let sdl = sdl2::init().unwrap();
    let video = sdl.video().unwrap();

    let window = video
        .window("qrcodie — scan a Wi-Fi QR code", WIDTH as u32, HEIGHT as u32)
        .position_centered()
        .build()
        .unwrap();

    let mut canvas = window.into_canvas().build().unwrap();
    let texture_creator = canvas.texture_creator();
    let mut texture = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, WIDTH as u32, HEIGHT as u32)
        .unwrap();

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
        resolution: (WIDTH as u32, HEIGHT as u32),
        format: b"YUYV",
        ..Default::default()
    });

    if let Err(e) = camera_start {
        eprintln!("❌ Failed to start camera stream: {}", e);
        eprintln!("💡 Camera may be in use by another application");
        bail!("could not start camera stream on {}", device);
    }

    let mut last_decoded = String::new();
    let mut event_pump = sdl.event_pump().unwrap();
    let mut frame_count: u64 = 0;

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
        let mut y_plane = vec![0u8; WIDTH * HEIGHT];
        for i in 0..WIDTH * HEIGHT {
            y_plane[i] = frame[i * 2];
        }

        // Chroma planes: YUYV is 4:2:2 (one U/V pair per two horizontal pixels);
        // IYUV wants 4:2:0, so average vertically adjacent pairs.
        let mut u_plane = vec![128u8; WIDTH * HEIGHT / 4];
        let mut v_plane = vec![128u8; WIDTH * HEIGHT / 4];
        for cy in 0..HEIGHT / 2 {
            for cx in 0..WIDTH / 2 {
                let top = (cy * WIDTH + cx * 2) * 2;
                let bot = top + WIDTH * 2;
                u_plane[cy * (WIDTH / 2) + cx] =
                    ((frame[top + 1] as u16 + frame[bot + 1] as u16) / 2) as u8;
                v_plane[cy * (WIDTH / 2) + cx] =
                    ((frame[top + 3] as u16 + frame[bot + 3] as u16) / 2) as u8;
            }
        }

        // Update display
        texture
            .update_yuv(
                None,
                &y_plane,
                WIDTH,
                &u_plane,
                WIDTH / 2,
                &v_plane,
                WIDTH / 2,
            )
            .unwrap();

        canvas.clear();
        canvas.copy(&texture, None, None).unwrap();
        canvas.present();

        // Decode with rqrr's built-in adaptive thresholding — far more robust
        // in uneven lighting than a single global threshold.
        let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(WIDTH, HEIGHT, |x, y| {
            y_plane[y * WIDTH + x]
        });
        let grids = prepared.detect_grids();

        // Status update
        if frame_count.is_multiple_of(90) {
            if grids.is_empty() {
                println!("⏳ Scanning... (frame {})", frame_count);
            } else {
                println!("👁️  {} QR grid(s) detected, attempting decode...", grids.len());
            }
        }

        for grid in grids {
            match grid.decode() {
                Ok((_, content)) => {
                    if content == last_decoded {
                        continue;
                    }

                    last_decoded = content.clone();
                    println!("\n🎯 QR Code detected and decoded!");
                    println!("Raw content: {}\n", content);

                    match parse_wifi_string(&content) {
                        Some((ssid, password, security, hidden)) => {
                            if connect_to_wifi(&ssid, &password, &security, hidden)? {
                                println!("\n👋 Done — exiting.");
                                std::thread::sleep(std::time::Duration::from_millis(1200));
                                break 'running;
                            }
                            println!("\nContinuing to scan...\n");
                        }
                        None => {
                            println!("📄 Not a Wi-Fi QR code — continuing to scan...\n");
                        }
                    }
                }
                Err(e) => {
                    if frame_count.is_multiple_of(90) {
                        println!("⚠️  QR grid found but decode failed: {:?}", e);
                    }
                }
            }
        }
    }

    Ok(())
}
