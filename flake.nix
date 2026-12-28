{
  description = "Notas development environment";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      nixpkgs,
      flake-utils,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        linuxLibs = pkgs.lib.optionals pkgs.stdenv.isLinux (
          with pkgs;
          [
            fontconfig
            freetype
            libGL
            libx11
            libxcb
            libxcursor
            libxi
            libxkbcommon
            libxrandr
            libxrender
            vulkan-loader
            wayland
          ]
        );
        runtimeLibs = pkgs.lib.makeLibraryPath linuxLibs;
        glibcLib = "${pkgs.stdenv.cc.libc}/lib";
        cargoRunnerEnv =
          if pkgs.stdenv.hostPlatform.isAarch64 then
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER"
          else
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER";
        cargoRunner = pkgs.writeShellScript "notas-cargo-runner" ''
          export LD_LIBRARY_PATH="${glibcLib}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}:/usr/lib"
          exec "$@"
        '';
      in
      {
        devShells.default = pkgs.mkShell {
          name = "notas";

          nativeBuildInputs = with pkgs; [
            cargo
            clippy
            cmake
            pkg-config
            rust-analyzer
            rustc
            rustfmt
          ];

          buildInputs = linuxLibs;

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

          shellHook = ''
            ${pkgs.lib.optionalString pkgs.stdenv.isLinux ''
              export LD_LIBRARY_PATH="${runtimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
              export ${cargoRunnerEnv}="${cargoRunner}"
            ''}export PATH="target/debug:$PATH"
          '';
        };
      }
    );
}
