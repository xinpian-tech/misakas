{
  description = "Misakas local Codex conversation harness";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
    in {
      devShells = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          markdownIt = pkgs.fetchzip {
            url = "https://registry.npmjs.org/markdown-it/-/markdown-it-15.0.3.tgz";
            hash = "sha256-SofWjMMFgVtD/SPqCVEJWV6IZaneTJBSESXIQY7vim4=";
          };
        in {
          default = pkgs.mkShell {
            MISAKAS_MARKDOWN_IT = "${markdownIt}";
            packages = with pkgs; [ cargo rustc rustfmt typescript codex bubblewrap postgresql_16 ];
          };
        });
    };
}
