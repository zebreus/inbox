# A directory of Hermes skills with the inbox's, for skills.external_dirs.
{ runCommandLocal }:
runCommandLocal "inbox-hermes-skill" { } ''
  mkdir $out
  cp -r ${../skill} $out/inbox
''
