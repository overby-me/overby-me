# replacement.nix ORIGINAL OURS: what system.replaceDependencies puts in the place of a package of nixpkgs: the programs of OURS, and
# those of ORIGINAL that are scripts and that OURS lacks, like zgrep. Programs in C that OURS lacks are gone.
{pkgs}: original: ours:
pkgs.runCommandLocal
# Paths are replaced in finished files, so ours has to be as long as the original's. With the same name it always is.
(builtins.substring 33 (-1) (baseNameOf (builtins.unsafeDiscardStringContext original.outPath)))
{} ''
  mkdir -p $out/bin
  ln -s ${ours}/bin/* $out/bin/
  for program in ${original}/bin/*; do
    name=$(basename $program)
    if [ ! -e $out/bin/$name ] && [ "$(head -c 2 $program)" = '#!' ]; then
      # Not a link to the original: it would be replaced by a link to this, without an end.
      sed 's,${original},'$out',g' $program > $out/bin/$name
      chmod +x $out/bin/$name
    fi
  done
''
