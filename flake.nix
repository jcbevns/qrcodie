{
  description = "qrcodie — point a webcam at a Wi-Fi QR code, the laptop joins";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        qrcodie = pkgs.callPackage ./package.nix { };
        default = qrcodie;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          buildInputs = with pkgs; [
            SDL2
            libv4l
          ];
          nativeBuildInputs = with pkgs; [
            pkg-config
            cargo
            rustc
            clippy
            rust-analyzer
          ];
        };
      });
    };
}
