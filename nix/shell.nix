{ inputs, ... }:
{
  systems = [
    "x86_64-linux"
    "aarch64-linux"
    "aarch64-darwin"
  ];

  perSystem =
    { inputs', pkgs, ... }:
    let
      # v6.1.0 filters out docs and CONTRIBUTING.md used by include_str! in src/explain.rs.
      rust-anything = inputs'.rust-anything.packages.default.overrideAttrs (_: {
        src = inputs.rust-anything.outPath;
      });
    in
    {
      devShells.default = pkgs.mkShell {
        packages = [
          pkgs.rustup
          pkgs.openssl
          pkgs.bacon
          pkgs.cargo-expand
          rust-anything
        ];
      };
    };
}
