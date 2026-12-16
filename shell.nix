{pkgs ? import <nixpkgs> {}}:
pkgs.mkShell {
  nativeBuildInputs = with pkgs; [
    rustup
  ];
  buildInputs = with pkgs; [
    podman
  ];
  shellHook = ''
    rustup default stable
    rustup component add rust-src rustfmt clippy
    rustup target add x86_64-unknown-linux-gnu

    git config set core.hooksPath githooks
  '';
  GIT_COMMIT_MSG_SCOPES = "lib devenv docs misc";
}
