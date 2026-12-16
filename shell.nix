{ pkgs ? import <nixpkgs> { } }:

let
  # Opt-in speech_graph test tools are added only when the test is enabled,
  # so normal development shells do not pull in audio/video machinery.
  speechTestTools =
    if builtins.getEnv "AERO_SPEECH_GRAPH_E2E" != "" then [
      pkgs.python3
      pkgs.ffmpeg-headless
      pkgs.espeak-ng
    ] else [];
in
pkgs.mkShell {
  packages = with pkgs; [
    pkg-config

    # Native libraries linked by gpui on Linux.
    freetype          # freetype-sys / zed-font-kit
    libxkbcommon      # xkbcommon crate (links libxkbcommon and libxkbcommon-x11)

    # C/asm toolchain for aws-lc-sys (via ureq -> rustls), plus build scripts.
    cmake
    clang
    perl

    # Local speech-to-text (CPU) used by src/speech.rs.
    whisper-cpp
  ] ++ speechTestTools;

  # Captured at compile time by src/speech.rs so the GUI app can still find
  # whisper-cli when launched outside nix-shell (where PATH is minimal).
  AERO_WHISPER_CLI_BUILD = "${pkgs.whisper-cpp}/bin/whisper-cli";
}
