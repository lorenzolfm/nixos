{
  writeShellApplication,
  gh,
  python3,
  stitch-cli,
}:
writeShellApplication {
  name = "stitch-issue-sync";
  runtimeInputs = [gh python3 stitch-cli];
  text = ''exec python3 ${./sync_issues.py} "$@"'';
}
