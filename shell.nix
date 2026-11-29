{ pkgs ? import <nixpkgs> {} }:

let
  rust-overlay = import (builtins.fetchTarball "https://github.com/oxalica/rust-overlay/archive/master.tar.gz");
  pkgs-with-rust = import <nixpkgs> {
    overlays = [ rust-overlay ];
  };
in
pkgs-with-rust.mkShell {
  buildInputs = with pkgs-with-rust; [
    rust-bin.stable.latest.default
    pkg-config
    v4l-utils
    libv4l
    SDL2
  ];
}


