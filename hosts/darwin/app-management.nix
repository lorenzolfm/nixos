# Imported by work-macbook only.
#
# Each switch copies the apps into /Applications/Nix Apps, which takes the App
# Management permission (Privacy & Security) for the app that ran the switch:
# Ghostty, or lune when the switch runs in a lune pane. nix-darwin checks for
# the permission first, and when it is missing runs
# `tccutil reset SystemPolicyAppBundles`, which takes the permission away from
# every app, not only the one that lacked it. So a switch from lune took it from
# Ghostty, the next from Ghostty took it from lune, and so on with every switch.
#
# This keeps the check and drops that reset: an app without the permission
# still aborts the switch and gets the macOS notification, and the apps that
# were given it keep it. A denied app gets no new prompt; turn it on by hand in
# Privacy & Security > App Management.
{lib, ...}: {
  # The checks run as one bash script, so this function stands in for the
  # command from here on. Every other tccutil call still goes through.
  system.checks.text = lib.mkBefore ''
    tccutil() {
      if [[ "$*" == "reset SystemPolicyAppBundles" ]]; then
        return 0
      fi
      command tccutil "$@"
    }
  '';
}
