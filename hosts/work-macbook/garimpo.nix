# A second Mac worker for Garimpo, as lune's checks need a Mac and one was not
# enough: iOS checks waited for up to two hours (2026-12-27).
#
# This Mac is on the work tailnet, so it can't reach the server. The desktop
# brings the server's worker calls, and only those, to this Mac's loopback:
# ../desktop/work-mac-ci.nix. Without that tunnel the worker is off.
#
# There is no sops here, so the pairing token goes in by hand, once, after the
# first switch:
#
#   garimpo admin pairing-token create --machine work-macbook --accept person-pushed
#   sudo install -o _garimpo -m 0400 /dev/stdin /private/etc/garimpo-worker-token
#
# launchd keeps trying until the file is there. The worker then has a credential
# of its own, but the file has to stay.
{lib, ...}: {
  imports = [../darwin/garimpo.nix];

  services.garimpo-worker = {
    enable = true;
    tokenFile = "/private/etc/garimpo-worker-token";
    serverUrl = "http://127.0.0.1:50151";
    name = "work-macbook";
    labels = ["work-macbook"];
    # Twice the personal Mac's disk, so stop later: at 92% it still has 70 GiB
    # free, and new jobs stop at 87%.
    availabilityGate.maxRootDiskPercent = 92;
  };

  # A tunnel that dies with the desktop's power would hold the port for hours.
  environment.etc."ssh/sshd_config.d/200-ships-tunnel.conf".text = ''
    Match User ships
      ClientAliveInterval 30
      ClientAliveCountMax 3
  '';

  # The iOS check needs the parts Xcode installs on its first launch.
  system.activationScripts.postActivation.text = lib.mkAfter ''
    if ! /usr/bin/xcodebuild -checkFirstLaunchStatus; then
      /usr/bin/xcodebuild -runFirstLaunch || echo "warning: Xcode is not set up for CI" >&2
    fi
  '';
}
