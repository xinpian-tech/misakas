{
  description = "Misakas federation agent framework and local Codex conversation harness";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forEachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forEachSystem (pkgs:
        let
          fs = pkgs.lib.fileset;
          misakas = pkgs.rustPlatform.buildRustPackage {
            pname = "misakas";
            version = "0.1.0";
            src = fs.toSource {
              root = ./.;
              fileset = fs.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
                ./sql
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            # The NixOS VM test (`checks.<system>.federation-demo`) and `cargo test`
            # cover end-to-end verification; unit tests reading `studio/public` are skipped here.
            doCheck = false;
          };
        in {
          inherit misakas;
          default = misakas;
        });

      nixosModules = {
        misakas = import ./nix/module.nix { inherit self; };
        default = self.nixosModules.misakas;
      };

      checks = forEachSystem (pkgs: {
        federation-demo = import ./nix/federation-demo.nix {
          inherit pkgs;
          misakasPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.misakas;
          misakasModule = self.nixosModules.misakas;
        };

        local-deployment = import ./nix/local-deployment-test.nix {
          inherit pkgs;
          misakasPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.misakas;
          misakasModule = self.nixosModules.misakas;
        };
      });

      apps = forEachSystem (pkgs:
        let
          sys = pkgs.stdenv.hostPlatform.system;
        in {
          federation-demo-interactive = {
            type = "app";
            program = "${self.checks.${sys}.federation-demo.driverInteractive}/bin/nixos-test-driver";
          };
        });

      devShells = forEachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt nodejs_24 codex bubblewrap postgresql_16 ];
        };
      });
    };
}
