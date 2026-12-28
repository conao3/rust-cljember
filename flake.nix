{
  description = "cljember: Zero-config warm nREPL and changed-namespace test verification CLI for Clojure coding agents";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    leanfran.url = "github:conao3/lean-leanfran";
    leanfran.inputs.nixpkgs.follows = "nixpkgs";
    leankeel = {
      url = "github:conao3/rust-leankeel";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.leanfran.follows = "leanfran";
    };
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.treefmt-nix.flakeModule ];
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];
      perSystem =
        { pkgs, system, ... }:
        {
          packages.default = pkgs.rustPlatform.buildRustPackage {
            pname = "cljember";
            version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            env.LEANFRAN_OFFLINE = "1";
            meta = {
              mainProgram = "cljember";
              license = pkgs.lib.licenses.asl20;
              platforms = pkgs.lib.platforms.unix;
            };
          };
          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              clj-kondo
              clippy
              clojure
              gitMinimal
              gnumake
              lean4
              python3
              rust-analyzer
              rustc
              rustfmt
              inputs.leanfran.packages.${system}.leanfran
              (inputs.leanfran.packages.${system}.cargo-leanfran.overrideAttrs { doCheck = false; })
              (inputs.leankeel.packages.${system}.default.overrideAttrs { doCheck = false; })
            ];
            LEANFRAN_CLI = "${inputs.leanfran.packages.${system}.leanfran}/bin/leanfran";
            LEAN_SYSROOT = "${pkgs.lean4}";
          };
          treefmt.programs.nixfmt.enable = true;
          treefmt.programs.rustfmt.enable = true;
        };
    };
}
