# Programs upstream's tests use that nixpkgs does not have.
{pkgs}: {
  # TEST-21-DFUZZER
  dfuzzer = pkgs.stdenv.mkDerivation (final: {
    pname = "dfuzzer";
    version = "2.6";
    src = pkgs.fetchFromGitHub {
      owner = "dbus-fuzzer";
      repo = "dfuzzer";
      rev = "v${final.version}";
      hash = "sha256-Fv0QPuOwTms0nMw9MDA6y3firFiyHKlA4ZZEP0Wt030=";
    };
    nativeBuildInputs = with pkgs; [meson ninja pkg-config];
    buildInputs = [pkgs.glib];
    mesonFlags = ["--sysconfdir=/etc"];
    installPhase = ''
      install -D -t $out/bin dfuzzer
      install -D -m 0644 -t $out/etc ../src/dfuzzer.conf
    '';
  });

  # TEST-85-NETWORK. ISC no longer maintains it, but upstream's configuration of
  # the server is for this one.
  dhcp = pkgs.stdenv.mkDerivation (final: {
    pname = "dhcp";
    version = "4.4.3-P1";
    src = pkgs.fetchurl {
      url = "https://downloads.isc.org/isc/dhcp/${final.version}/dhcp-${final.version}.tar.gz";
      hash = "sha256-CsQWu1WZfKhjIXT9EHN/1hzbjbonUhYKM1d1vCHcc8c=";
    };
    nativeBuildInputs = [pkgs.perl];
    configureFlags = [
      "--enable-paranoia"
      "--sysconfdir=/etc"
      "--localstatedir=/var"
    ];
    # It comes with a libdns of its own, from the times of C17.
    env.NIX_CFLAGS_COMPILE = "-std=gnu17 -Wno-error";
    # The bundled libraries are built by the first compilation that needs them.
    enableParallelBuilding = false;
    installPhase = "install -D -t $out/bin server/dhcpd";
  });
}
