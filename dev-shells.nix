pkgs: {
  # Plugins clone with git, fff and blink fetch their binaries with curl, and
  # nvim-treesitter compiles parsers with tree-sitter and a C compiler.
  nvim = pkgs.mkShell {
    packages = with pkgs; [
      curl
      git
      neovim
      tree-sitter
    ];
  };

  # The skills CLI, which installs into ~/.agents (home/.agents).
  skills = pkgs.mkShellNoCC {
    packages = with pkgs; [
      git
      nodejs
    ];
  };
}
