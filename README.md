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

- `q` or `Esc` quits.
- After scanning a Wi-Fi code it asks to confirm, connects with `nmcli`,
  and exits on success.
- No `sudo` needed — your user just needs permission to manage NetworkManager
  (the default on desktop installs).

## QR format

Parses the standard `WIFI:T:WPA;S:ssid;P:password;;` payload, including
backslash escapes (`\;`, `\:`, `\\`, ...) that Android uses for special
characters, plus `H:true` for hidden networks.
