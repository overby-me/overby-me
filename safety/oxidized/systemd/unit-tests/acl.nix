# libacl, the tools of acl, and their tests, for crates/sd-basic: `src/tests/acl_oracle.rs` and `tests/libacl.rs`. Two functions of the library are visible
# here that otherwise are not, those for the form in an extended attribute, and none has a version, since the library that stands in for it has none.
{pkgs}:
pkgs.acl.overrideAttrs (old: {
  pname = "acl-tests";
  outputs = ["out"];
  nativeBuildInputs = old.nativeBuildInputs ++ [pkgs.perl];
  hardeningDisable = ["bindnow" "relro"];
  postPatch =
    (old.postPatch or "")
    + ''
      echo '{ global: acl_*; perm_copy_*; __acl_from_xattr; __acl_to_xattr; local: *; };' >exports
      for function in 'acl_t __acl_from' 'char *__acl_to'; do
        substituteInPlace libacl/__acl_''${function#*__acl_}_xattr.h --replace-fail "$function" "__attribute__((visibility(\"default\"))) $function"
      done
    '';
  postBuild = "make libtestlookup.la";
  postInstall = ''
    cp -r test $out/tests
    cp .libs/libtestlookup.so $out/lib/
    chmod +x $out/tests/{run,make-tree,sort-getfacl-output}
    patchShebangs --build $out/tests
  '';
})
