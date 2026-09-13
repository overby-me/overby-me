{
  services.kanata = {
    enable = true;

    keyboards.default = {
      devices = [];
      extraDefCfg = ''
        process-unmapped-keys yes
        linux-dev-names-exclude ("TrackPoint Keyboard II")
      '';
      config = ''
        (defsrc
          caps
          left down up   rght
          h    j    k    l
        )

        (defalias
          nav (tap-hold 200 200 caps (layer-while-held nav))
        )

        (deflayer base
          @nav
          XX   XX   XX   XX
          h    j    k    l
        )

        (deflayer nav
          _
          XX   XX   XX   XX
          left down up   rght
        )
      '';
    };

    keyboards.trackpoint = {
      devices = [];
      extraDefCfg = ''
        process-unmapped-keys yes
        linux-dev-names-include ("TrackPoint Keyboard II")
      '';
      config = ''
        (deflocalkeys-linux
          fnkey 464
        )

        (defalias
          fn (layer-while-held fnlayer)
        )

        (defsrc
          fnkey lctl f1   f2   f3   f4   f5     f6
        )

        (deflayer base
          lctl  @fn  f1   f2   f3   f4   f5     f6
        )

        (deflayer fnlayer
          lctl  @fn  mute vold volu XX   brdown brup
        )
      '';
    };
  };
}
