# qrcodie

A tiny Rust tool that turns your webcam into a Wi-Fi QR scanner.

Show your phone's "Share Wi-Fi" QR code to your laptop camera: qrcodie shows a
live preview, decodes the code, and connects via NetworkManager (`nmcli`).
It exits once connected. Release binary is ~1 MB.

## Build (NixOS)

```
nix-shell            # or just `cd` in if you use direnv (`.envrc` has `use nix`)
cargo build --release
```

## Run

```
./target/release/qrcodie              # uses /dev/video0
./target/release/qrcodie /dev/video2  # pick a camera
```

Everything happens in the window — you can launch it from a WM keybind or
launcher, no terminal needed:

- live camera preview (720p if the camera supports it, VGA fallback)
- dim brackets at the frame corners while scanning; a bright box snaps
  around any QR code it finds
- status pill: gray = scanning, yellow = QR found, red flash = decode
  failed (hold the code still), green flash = decoded
- a confirmation dialog pops up in the window when a Wi-Fi code is read:
  press `y`/`Enter` to connect or `n`/`Esc` to skip — or just click the
  buttons; `nmcli` runs in the background so the window stays live
- any other QR content (URLs, plain text) or barcode (EAN, UPC, Code 128,
  ...) pops up a **copy dialog**: press `c`/`Enter` or click `c: COPY`
  to copy it to the clipboard, `n`/`Esc` to skip
- the log panel on the right lists every decode attempt, failure reason,
  and connection result

Keys: `y` / `n` / `c` at prompts (mouse works too), `d` decoder view,
`q` / `Esc` quit. The app exits after a successful connect. No `sudo`
needed — your user just needs permission to manage NetworkManager (the
default on desktop installs).

## QR format

Parses the standard `WIFI:T:WPA;S:ssid;P:password;;` payload, including
backslash escapes (`\;`, `\:`, `\\`, ...) that Android uses for special
characters, plus `H:true` for hidden networks.

## Testing

The decoder is tested without camera hardware: tests render synthetic QR
codes into greyscale "frame buffers" and push them through the exact same
zedbar scanner config as live scanning — normal codes, dark-mode
(inverted) codes, and non-Wi-Fi payloads.

```
cargo test
```

## Decoding

Uses [zedbar](https://zedbar.org), a pure-Rust port of the ZBar library —
the same engine as CoBang and zbarcam. ZBar thresholds adaptively along
scan lines (no global black/white decision), retries undecoded finder
regions at higher zoom, and can detect dark-mode (inverted) QR codes.
Press `d` in the window to inspect the full-resolution luma frame the
decoder receives.

Besides QR codes, all common 1D barcode symbologies are enabled (EAN,
UPC, Code 128/39/93, Codabar, Interleaved 2 of 5, GS1 DataBar) — scanned
content that is not a Wi-Fi code opens the copy dialog instead of
connecting. Clipboard uses SDL2 (X11/Wayland), no external tools.

## License

GPL-3.0-or-later for qrcodie itself. Links against
[zedbar](https://zedbar.org) (LGPL-3.0-or-later), rscam, and SDL2 — all
free-software friendly.
