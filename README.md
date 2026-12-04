<div align="center">

<pre>
                                 .___.__          ## ##. ## ##
  _____________   ____  ____   __| _/|__| ____    #  # . # . #
 / ____/\_  __ \_/ ___\/  _ \ / __ | |  |/ __ \   ## ##. ## ##
&lt; &lt;_|  | |  | \/\  \__(  &lt;_&gt; ) /_/ | |  \  ___/        # # . #
 \__   | |__|    \___  &gt;____/\____ | |__|\___  &gt;  ## # . ## .#
    |__|             \/           \/         \/   # # . ## ###
</pre>

**point a webcam at a wi-fi qr code — the laptop joins the network.**

other codes (urls, text, barcodes) → `c` copies them to your clipboard.

<img src="screenshots/main.png" width="80%"/>

</div>

## screenshots

<p align="center">
  <img src="screenshots/01-scanning.png" width="32.5%"/>
  <img src="screenshots/02-connect.png" width="32.5%"/>
  <img src="screenshots/03-copy.png" width="32.5%"/>
</p>

## install

```
nix profile install github:jcbevns/qrcodie
```

not on nix? grab the binary from
[releases](https://github.com/jcbevns/qrcodie/releases) — needs SDL2,
libv4l2 and NetworkManager from your distro

## run

```
qrcodie              # /dev/video0
qrcodie /dev/video2
```

`y` connect · `n` skip · `c` copy · `q` quit
(mouse works on the dialog buttons)

## how

zedbar — a pure-rust port of zbar, the engine behind cobang & zbarcam —
decodes; nmcli connects.

## tiny

- single ~1.3 MB binary
- no daemon, no config, nothing in the background — it exits once connected
- needs: SDL2 + libv4l (display + camera), and **NetworkManager** (`nmcli`)
  to actually join a network

no nmcli? it still reads codes and offers to copy the password — the panel
says so at startup instead of failing after you scan.

## trust

- connecting always needs an explicit `y` — a random QR can't silently
  hijack your network. press `n` on codes you don't trust.
- passwords never get logged or printed; only the in-window dialog shows them
- `nmcli` runs without a shell, so an SSID can't inject commands

## hacking

```
nix-shell && cargo run --release
```

## license

qrcodie is GPL-3.0-or-later.

it's built from three free libraries: **zedbar** (the QR decoder,
LGPL-3.0), **rscam** (camera access, MIT) and **SDL2** (window + clipboard,
MIT). all free-software friendly, all credited here because good
dependencies deserve the shout-out.
