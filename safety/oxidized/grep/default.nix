{lib, ...}: {
  package = {lib, ...}:
    lib.buildCargoProject {
      pname = "oxidized-grep";

      src = lib.fileset.toSource {
        root = ./..;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./src
          ./../pcre2/Cargo.toml
          ./../pcre2/Cargo.lock
          ./../pcre2/src
        ];
      };

      manifestDir = "grep";

      rootAttrs.postInstall = ''
        ln -s $out/bin/grep $out/bin/egrep
        ln -s $out/bin/grep $out/bin/fgrep
      '';

      meta = {
        description = "A GNU grep-compatible pattern matching tool written in Rust";
        homepage = "https://tangled.org/overby.me/overby.me/tree/main/rust/grep";
        license = lib.licenses.mit;
        mainProgram = "grep";
        platforms = lib.platforms.linux;
      };
    };

  checks = let
    testNames = [
      "backref"
      "backref-alt"
      "backref-word"
      "backslash-dot"
      "bre"
      "context-0"
      "count-newline"
      "empty"
      "empty-line"
      "ere"
      "fedora"
      "fgrep-longest"
      "file"
      "foad1"
      "grep-dir"
      "high-bit-range"
      "include-exclude"
      "initial-tab"
      "khadafy"
      "match-lines"
      "max-count-vs-context"
      "multiple-begin-or-end-line"
      "null-byte"
      "options"
      "posix-bracket"
      "r-dot"
      "spencer1"
      "status"
      "two-chars"
      "two-files"
      "word-multi-file"
      "z-anchor-newline"
      "backslash-s-and-repetition-operators"
      "case-fold-backref"
      "case-fold-backslash-w"
      "case-fold-char-class"
      "case-fold-char-range"
      "case-fold-char-type"
      "char-class-multibyte"
      "char-class-multibyte2"
      "c-locale"
      "dfaexec-multibyte"
      "empty-line-mb"
      "mb-dot-newline"
      "mb-non-UTF8-overrun"
      "mb-non-UTF8-word-boundary"
      "multibyte-white-space"
      "prefix-of-multibyte"
      "sjis-mb"
      "surrogate-pair"
      "surrogate-search"
      "turkish-eyes"
      "turkish-I"
      "turkish-I-without-dot"
      "unibyte-binary"
      "unibyte-bracket-expr"
      "unibyte-negated-circumflex"
      "word-delim-multibyte"
      "word-multibyte"
      "color-colors"
      "pcre"
      "pcre-abort"
      "pcre-context"
      "pcre-count"
      "pcre-o"
      "pcre-w"
      "pcre-wx-backref"
      "pcre-z"
      "big-match"
      "dfa-coverage"
      "dfa-heap-overrun"
      "dfa-infloop"
      "dfa-invalid-utf8"
      "fgrep-infloop"
      "fillbuf-long-line"
      "fmbtest"
      "hash-collision-perf"
      "inconsistent-range"
      "kwset-abuse"
      "repetition-overflow"
      "reversed-range-endpoints"
      "stack-overflow"
      "triple-backref"
      "binary-file-matches"
      "epipe"
      "grep-dev-null"
      "grep-dev-null-out"
      "in-eq-out-infloop"
      "max-count-overread"
      "proc"
      "skip-device"
      "skip-read"
      "symlink"
      "warn-char-classes"
      "write-error-msg"
      "bogus-wctob"
      "version-pcre"
      "y2038-vs-32-bit"
      "backslash-s-vs-invalid-multibyte"
      "encoding-error"
      "invalid-multibyte-infloop"
      "big-hole"
      "backref-multibyte-slow"
      "utf8-bracket"
      "many-regex-performance"
      "long-pattern-perf"
      "case-fold-titlecase"
      "100k-entries"
      "mb-non-UTF8-perf-Fw"
      "mb-non-UTF8-performance"
      "spencer1-locale"
      "yesno"
      "glibc-infloop"
      "long-line-vs-2GiB-read"
    ];
  in
    lib.listToAttrs (
      map (name: {
        name = "test-${name}";
        value = pkgs: import ./testsuite.nix {inherit pkgs name;};
      })
      testNames
    );
}
