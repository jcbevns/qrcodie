{
  lib,
  rustPlatform,
  pkg-config,
  SDL2,
  libv4l,
}:

rustPlatform.buildRustPackage {
  pname = "qrcodie";
  version = "0.5.0";

  # prune the build dir, keep everything else
  src = lib.cleanSourceWith {
    src = lib.cleanSource ./.;
    filter = path: type: baseNameOf path != "target";
  };

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [
    SDL2
    libv4l
  ];

  meta = with lib; {
    description = "Point a webcam at a Wi-Fi QR code — the laptop joins the network";
    homepage = "https://github.com/jcbevns/qrcodie";
    license = licenses.gpl3Plus;
    mainProgram = "qrcodie";
    platforms = platforms.linux;
  };
}
