//! Screenshot generator (test-only): renders the real UI headless — SDL2
//! software renderer on a surface, synthetic camera frames, and the real
//! zedbar decoder for the overlay positions — and saves BMPs of each state.
//!
//! Run: `cargo test --release screenshots -- --ignored --nocapture`
//! then convert: `for f in screenshots/*.bmp; do convert $f ${f%.bmp}.png; done`

#[cfg(test)]
mod screenshots {
    use crate::panel::{self, Panel};
    use crate::synth::render_qr_frame;
    use crate::{
        modal_ui, preview_planes_into, Modal, Pending, Status, Ui, PANEL_W, PREVIEW_W,
    };
    use sdl2::pixels::PixelFormatEnum;
    use sdl2::surface::Surface;
    /// Deterministic per-pixel noise for a camera-ish look.
    fn noise(x: usize, y: usize) -> u8 {
        let mut h = (x as u32).wrapping_mul(2654435761) ^ (y as u32).wrapping_mul(340573321);
        h ^= h >> 16;
        h = h.wrapping_mul(0x7feb352d);
        h ^= h >> 15;
        (h % 17) as u8
    }

    /// A full-resolution camera frame: light-grey noisy background with a
    /// soft vignette and the QR code centered.
    fn synth_frame(payload: &str, cam_w: usize, cam_h: usize) -> Vec<u8> {
        let (qr, qdim) = render_qr_frame(payload, 10, 3, false);
        let mut buf = vec![0u8; cam_w * cam_h];
        for y in 0..cam_h {
            for x in 0..cam_w {
                let vign = (13 * (x as i64 - cam_w as i64 / 2).abs() / cam_w as i64) as u8;
                buf[y * cam_w + x] = 199 - vign - 6 + noise(x, y);
            }
        }
        let ox = (cam_w - qdim as usize) / 2;
        let oy = (cam_h - qdim as usize) / 2;
        for y in 0..qdim as usize {
            for x in 0..qdim as usize {
                buf[(oy + y) * cam_w + ox + x] = qr[y * qdim as usize + x];
            }
        }
        buf
    }

    /// Synthetic frames are pure luma — downsample directly with neutral
    /// chroma instead of the YUYV path the camera path uses.
    fn luma_to_preview(
        y_full: &[u8],
        cam_w: usize,
        cam_h: usize,
        pw: usize,
        ph: usize,
        y_disp: &mut [u8],
        u_disp: &mut [u8],
        v_disp: &mut [u8],
    ) {
        let sx = cam_w / pw;
        let sy = cam_h / ph;
        for yd in 0..ph {
            for xd in 0..pw {
                y_disp[yd * pw + xd] = y_full[(yd * sy) * cam_w + xd * sx];
            }
        }
        u_disp.fill(128);
        v_disp.fill(128);
    }

    #[test]
    #[ignore]
    fn generate() {
        let sdl = sdl2::init().unwrap();
        let _video = sdl.video().unwrap();

        const CAM_W: usize = 1280;
        const CAM_H: usize = 720;
        const PH: usize = 360;
        std::fs::create_dir_all("screenshots").unwrap();

        // surface canvas + textures (software renderer)
        let surface =
            Surface::new((PREVIEW_W + PANEL_W) as u32, PH as u32, PixelFormatEnum::ABGR8888)
                .unwrap();
        let mut canvas = surface.into_canvas().unwrap();
        let tc = canvas.texture_creator();
        let camera_tex = tc
            .create_texture_streaming(PixelFormatEnum::IYUV, PREVIEW_W as u32, PH as u32)
            .unwrap();
        let debug_tex = tc
            .create_texture_streaming(PixelFormatEnum::IYUV, CAM_W as u32, CAM_H as u32)
            .unwrap();
        let mut panel = Panel::new(&tc, PANEL_W, PH);
        panel.log("camera: /dev/video0 (1280x720 @10fps)", panel::DIM);
        panel.log("show a wifi QR code to the camera", panel::DIM);
        panel.log("d: decoder view, q: quit", panel::DIM);

        let mut ui = Ui {
            canvas,
            camera_tex,
            debug_tex,
            panel,
            preview_w: PREVIEW_W,
            preview_h: PH,
        };

        // synthetic wifi frame + real decode for the overlay position
        let payload = "WIFI:T:WPA;S:HomeNet;P:hunter2;;";
        let y_full = synth_frame(payload, CAM_W, CAM_H);
        let mut y_disp = vec![0u8; PREVIEW_W * PH];
        let mut u_disp = vec![128u8; PREVIEW_W * PH / 4];
        let mut v_disp = vec![128u8; PREVIEW_W * PH / 4];
        luma_to_preview(&y_full, CAM_W, CAM_H, PREVIEW_W, PH, &mut y_disp, &mut u_disp, &mut v_disp);
        ui.camera_tex
            .update_yuv(None, &y_disp, PREVIEW_W, &u_disp, PREVIEW_W / 2, &v_disp, PREVIEW_W / 2)
            .unwrap();

        let config = zedbar::DecoderConfig::new()
            .enable(zedbar::config::QrCode)
            .test_inverted(true)
            .retry_undecoded_regions(true)
            .scan_density(2, 2);
        let mut scanner = zedbar::Scanner::with_config(config);
        let mut zimg = zedbar::Image::from_gray(&y_full, CAM_W as u32, CAM_H as u32).unwrap();
        let result = scanner.scan(&mut zimg);
        let bbox_img: Option<[i32; 4]> = result.iter().find_map(|s| {
            s.bounds()
                .map(|b| [b.x, b.y, b.x + b.width as i32, b.y + b.height as i32])
        });
        let scale = PREVIEW_W as f32 / CAM_W as f32;
        let disp_bbox: Option<[i32; 4]> = bbox_img.map(|[x0, y0, x1, y1]| {
            let pad = (10.0 * scale) as i32;
            [
                ((x0 as f32 * scale) as i32 - pad).max(0),
                ((y0 as f32 * scale) as i32 - pad).max(0),
                (((x1 + 1) as f32 * scale) as i32 + pad).min(PREVIEW_W as i32),
                (((y1 + 1) as f32 * scale) as i32 + pad).min(PH as i32),
            ]
        });

        // ---- shot 1: scanning
        ui.panel.log("[0009] qr found, not readable yet", panel::ERR);
        ui.present(Status::Scanning, None, None, None, false, "");
        ui.canvas
            .surface()
            .save_bmp("screenshots/01-scanning.bmp")
            .unwrap();
        ui.panel.lines_last_removed();

        // ---- shot 2: wifi confirm
        let modal = Modal::Wifi(Pending {
            ssid: "HomeNet".into(),
            password: "hunter2".into(),
            security: "WPA".into(),
            hidden: false,
        });
        let mui = modal_ui(&modal, PREVIEW_W, PH);
        ui.panel
            .log(&format!("[0018] decoded: {}", payload), panel::DATA);
        ui.panel
            .log("connect to \"HomeNet\"? y/n in the window", panel::WARN);
        ui.present(
            Status::Confirming,
            Some(panel::OK),
            disp_bbox,
            Some(&mui),
            false,
            "",
        );
        ui.canvas
            .surface()
            .save_bmp("screenshots/02-connect.bmp")
            .unwrap();

        // ---- shot 3: copy content (URL frame)
        let url = "https://github.com/jcbevns/qrcodie";
        let y_url = synth_frame(url, CAM_W, CAM_H);
        luma_to_preview(&y_url, CAM_W, CAM_H, PREVIEW_W, PH, &mut y_disp, &mut u_disp, &mut v_disp);
        ui.camera_tex
            .update_yuv(None, &y_disp, PREVIEW_W, &u_disp, PREVIEW_W / 2, &v_disp, PREVIEW_W / 2)
            .unwrap();
        let modal = Modal::Content {
            text: url.into(),
            kind: "QrCode".into(),
        };
        let mui = modal_ui(&modal, PREVIEW_W, PH);
        ui.panel.log(
            "[0042] decoded (QrCode): https://github.com/jcbevns/qrcodie",
            panel::DATA,
        );
        ui.panel
            .log("non-wifi content: c to copy, n to skip", panel::WARN);
        ui.present(
            Status::CopyConfirm,
            None,
            disp_bbox,
            Some(&mui),
            false,
            "",
        );
        ui.canvas
            .surface()
            .save_bmp("screenshots/03-copy.bmp")
            .unwrap();

        println!("screenshots written to ./screenshots/");
    }
}
