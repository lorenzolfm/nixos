{
  pkgs,
  claude-code,
  configurationRevision,
  llm-agents,
  rust-overlay,
  wt,
  ...
}: {
  imports = [
    ./disk-cleanup.nix
    ./garimpo-cache.nix
    ./github-token.nix
    ./home.nix
    ./lune.nix
  ];

  # Stamp the flake commit into the built generation so drift checks can tell
  # immediately when the running system lags behind `main`.
  system.configurationRevision = configurationRevision;

  nixpkgs.config.allowUnfree = true;
  nixpkgs.overlays = [rust-overlay.overlays.default];

  nix.settings = {
    experimental-features = [
      "nix-command"
      "flakes"
    ];
    extra-substituters = [
      # Prebuilt llm-agents packages (antigravity-cli, codex, pi).
      "https://cache.numtide.com"
    ];
    extra-trusted-public-keys = [
      "niks3.numtide.com-1:DTx8wZduET09hRmMtKdQDxNNthLQETkc/yaX7M4qK0g="
    ];
  };

  environment = {
    etc."nixos-revision".text = "${
      if configurationRevision != null
      then configurationRevision
      else "unknown"
    }\n";

    systemPackages = with pkgs; [
      atuin
      bash-language-server
      bat
      bitwarden-cli
      bottom
      (rust-bin.stable.latest.default.override {
        extensions = [
          "rust-src"
          "rust-analyzer"
        ];
      })
      cargo-nextest
      claude-code.packages.${pkgs.stdenv.hostPlatform.system}.claude-code
      diesel-cli
      direnv
      discord
      (callPackage ../../pkgs/ephyra-cli {})
      eza
      gh
      # A real git ahead of /usr/bin/git on macOS. That one is Apple's xcrun shim,
      # and inside a Nix dev shell DEVELOPER_DIR points it at the Nix apple-sdk,
      # which has no git, so it fails with "tool 'git' not found".
      git
      # nixpkgs only builds ghostty on Linux; macOS gets the upstream signed app.
      (
        if stdenv.hostPlatform.isDarwin
        then ghostty-bin
        else ghostty
      )
      gnupg
      google-chrome
      jq
      kubectl
      kubeseal
      llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.antigravity-cli
      llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.codex
      llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.pi
      lua-language-server
      neovim
      nil
      nixfmt
      nodejs_24
      obsidian
      openssl
      pkg-config
      ripgrep
      rust-script
      (callPackage ../../pkgs/sccache-worktree {})
      sql-formatter
      starship
      svelte-language-server
      tailscale
      (callPackage ../../pkgs/terminal-browser {})
      tree-sitter
      typescript-language-server
      vscode-langservers-extracted
      wt.packages.${pkgs.stdenv.hostPlatform.system}.default
      yaml-language-server
      yamlfmt
      zoxide
    ];

    variables = {
      EDITOR = "nvim";
      PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig:${pkgs.postgresql}/lib/pkgconfig";
      LIBRARY_PATH = "${pkgs.postgresql.lib}/lib";
      # pkgs/sccache-worktree, at the path home/.cargo/config.toml gives. Not its
      # store path: sessions keep their environment across rebuilds, and would
      # keep an old wrapper.
      RUSTC_WRAPPER = "/run/current-system/sw/bin/sccache";
    };
  };

  fonts.packages = [
    pkgs.nerd-fonts.fira-code
    pkgs.nerd-fonts.jetbrains-mono
  ];

  programs.fish.enable = true;

  services.openssh.enable = true;
  services.tailscale.enable = true;
}
