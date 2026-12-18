# nixos

The system and `$HOME` of every machine, in one flake: the desktop (`nixosConfigurations.nixos`)
and the two Macs (`darwinConfigurations.macbook`, `darwinConfigurations.work-macbook`).

- `hosts/` holds one directory per host, plus `common/` (every host) and `darwin/` (both Macs).
- `home/` holds the dotfiles, at their paths under `$HOME`.
- `pkgs/` holds packages nixpkgs lacks or that are patched here.

## Dotfiles

Home Manager links what `hosts/common/home-links.nix` lists from `home/` into `$HOME` on every
`rebuild`. The links point at the `main` worktree (`~/.config/nixos/main/home`), not the Nix store,
so an edit there takes effect without a rebuild, and tools that rewrite their own config
(lazy.nvim, wt, Claude Code, the skills CLI) keep working. An edit made in another worktree takes
effect once it is merged and pulled into `main`.

The switch fails, linking nothing, when the checkout is missing an entry, is not on `main`, or is
not where `/etc/nixos` (`/etc/nix-darwin` on the Macs) leads. It warns when files under `home/`
differ from the last commit: what a tool rewrote there is live but unchecked until
`nix flake check ~/.config/nixos/main` runs, which sees changes to tracked files but not untracked
ones. Between switches nothing checks; `git -C ~/.config/nixos/main status` shows the drift.

A new file under `home/` is not linked until it is covered by an entry in `home-links.nix`. The
`home-links` check enforces this.

Keep secrets out of every tracked file under `home/`, committed or not. A `rebuild` copies the
working tree of `main`, uncommitted edits to tracked files included, into the Nix store, which
every user on the machine can read. So a token a tool writes into, say, `.claude/settings.json`
lands there until the next garbage collection. Untracked files are not copied, and files outside
the linked entries, such as `~/.codex/auth.json`, never reach `home/`.

## Checks

`nix fmt` formats everything, and `nix flake check` runs the gates in `checks.nix`. CI
(`.github/workflows/check.yml`) also evaluates every host, lints with deadnix and statix, starts
Neovim on the pinned plugins and runs gitleaks over the history. The flake sees only the files git
tracks, so `git add` a new file before checking it.

Every Monday, `update-flake-lock.yml` opens a pull request for `flake.lock`, and `update.yml` one
each for Neovim's plugins and the installed skills.

## MacBook CI worker

The personal Mac opts in when `hosts/macbook/secrets.yaml` contains the encrypted
`garimpo-worker-token` key. Before pairing, Nix needs read access to the private
`lorenzolfm/garimpo` repo (see `hosts/common/github-token.nix`), and the worker gRPC
port at `garimpo.tail174781.ts.net:50051` must be reachable over Tailscale. Public CI
evaluates `macbook-public`, which omits the private worker module.

Lorenzo creates a pairing token for machine `macbook`, adds it with sops and runs
`sudo darwin-rebuild switch`. The launch agent checks every five minutes for AC
power, ten minutes of idle time and less than 85% disk use. Once eligible it pairs
and takes one job at a time. Check for `macbook` on Garimpo's Machines page.
The agent rechecks every 15 seconds and stops when the Mac becomes busy or switches
to battery. It reuses its credential in `~/Library/Application Support/garimpo-worker`
on subsequent starts. Keep the sops entry in place while the worker is enabled.
