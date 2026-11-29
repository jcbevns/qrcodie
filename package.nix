{
  lib,
  rustPlatform,
  pkg-config,
  SDL2,
  libv4l,
}:

rustPlatform.buildRustPackage {
  pname = "qrcodie";
  version = "0.5.2";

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

  postInstall = ''
    mkdir -p $out/share/applications $out/share/icons/hicolor/scalable/apps
    cp ${./assets/qrcodie.svg} $out/share/icons/hicolor/scalable/apps/qrcodie.svg
    cat > $out/share/applications/qrcodie.desktop <<EOF
[Desktop Entry]
Type=Application
Name=qrcodie
GenericName=Wi-Fi QR scanner
Comment=Point a webcam at a Wi-Fi QR code - the laptop joins the network
Exec=qrcodie
Terminal=false
Icon=qrcodie
Categories=Utility;Network;
Keywords=qr;wifi;scanner;webcam;
EOF
  '';

  meta = with lib; {
    description = "Point a webcam at a Wi-Fi QR code — the laptop joins the network";
    homepage = "https://github.com/jcbevns/qrcodie";
    license = licenses.gpl3Plus;
    mainProgram = "qrcodie";
    platforms = platforms.linux;
  };
}
