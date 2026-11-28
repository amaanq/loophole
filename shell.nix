{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
}:

let
  scope = import ./nix { inherit nixpkgs system; };
in
scope.callPackage (
  {
    lib,
    mkShell,
    rustc,
    cargo,
    clippy,
    rustfmt,
    pkg-config,
    rustPlatform,
    fontconfig,
    ffmpeg-headless,
    loophole,
    loophole-unwrapped,
  }:

  mkShell {
    packages = [
      rustc
      cargo
      clippy
      rustfmt
      pkg-config
      rustPlatform.bindgenHook
    ];
    buildInputs = [
      fontconfig
      ffmpeg-headless
    ];
    env = loophole.wrapperEnv // {
      LD_LIBRARY_PATH = lib.makeLibraryPath loophole-unwrapped.runtimeDependencies;
    };
  }
) { }
