# An aarch64-linux NixOS VM that builds for the Mac's nix-daemon.
#
# The stock builder (1 core, 3 GiB) came first, since cache.nixos.org holds it
# and a configured one has to be built on aarch64-linux. This one is built by
# that one. 8 of the Mac's 12 cores and 10 of its 24 GiB: lune's check is a
# Rust build plus ~1,450 tests. Two jobs at once, so two rustc-heavy builds fit
# in the memory.
{
  nix.linux-builder = {
    enable = true;
    # Start from an empty disk each time. A disk that was kept broke builds after
    # a switch replaced the builder: some files were empty, and Nix still had the
    # old system's files on record, though they are in the old system's image and
    # not on the disk. The disk is only a cache: the Mac keeps what the VM builds.
    ephemeral = true;
    maxJobs = 2;
    config = {
      imports = [../common/garimpo-cache.nix];
      # QEMU's DNS server asks the Mac's default nameservers, which don't know
      # the tailnet, so the cache's name never resolved. The VM does reach the
      # tailnet through the Mac, so ask Tailscale's own resolver for its names.
      services.dnsmasq = {
        enable = true;
        settings.server = ["/tail174781.ts.net/100.100.100.100"];
      };
      virtualisation = {
        cores = 8;
        darwin-builder.memorySize = 10 * 1024;
      };
    };
  };
}
