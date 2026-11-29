<div align="center">

```
________ ___________________  ________  ________  .______________  ## ##. ## ##
\_____  \\______   \_   ___ \ \_____  \ \______ \ |   \_   _____/  #  # . # . #
 /  / \  \|       _/    \  \/  /   |   \ |    |  \|   ||    __)_   ## ##. ## ##
/   \_/.  \    |   \     \____/    |    \|    `   \   ||        \  ## # . ## . 
\_____\ \_/____|_  /\______  /\_______  /_______  /___/_______  /  # # . ## ## 
       \__>      \/        \/         \/        \/            \/   ## # . ## ##
```

**point a webcam at a wi-fi qr code — the laptop joins the network.**

other codes (urls, text, barcodes) → `c` copies them to your clipboard.

<p align="center">
  <img src="screenshots/01-scanning.png" width="32.5%"/>
  <img src="screenshots/02-connect.png" width="32.5%"/>
  <img src="screenshots/03-copy.png" width="32.5%"/>
</p>

</div>

## install

```
nix profile install github:jcbevns/qrcodie
```

## run

```
qrcodie              # /dev/video0
qrcodie /dev/video2
```

`y` connect · `n` skip · `c` copy · `d` decoder view · `q` quit
(mouse works on the dialog buttons)

## how

zedbar — a pure-rust port of zbar, the engine behind cobang & zbarcam —
decodes; nmcli connects. ~1.3 mb binary, no terminal needed.

## hacking

```
nix-shell && cargo run --release
```

## license

GPL-3.0-or-later · links zedbar (LGPL-3.0+), rscam, SDL2
