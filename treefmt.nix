# `nix fmt` formats everything; `nix flake check` fails on anything unformatted.
{
  projectRootFile = "flake.nix";
  programs = {
    actionlint.enable = true;
    alejandra.enable = true;
    fish_indent = {
      enable = true;
      includes = [
        "*.fish"
        "home/.config/fish/aliases"
      ];
    };
    shellcheck = {
      enable = true;
      includes = [
        "*.sh"
        "home/.local/bin/cargo-notify"
      ];
    };
    stylua = {
      enable = true;
      settings = {
        indent_type = "Spaces";
        indent_width = 4;
        call_parentheses = "Input";
      };
    };
    taplo.enable = true;
  };
  settings = {
    on-unmatched = "debug";
    global.excludes = [
      # Installed from upstream and pinned by the lock file, so a local edit is lost on update.
      "home/.agents/skills/**"
      # Written by wt, which would undo any formatting on its next save.
      "home/.config/wt/config.toml"
    ];
  };
}
