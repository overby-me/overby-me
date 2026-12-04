{
  stateVersion,
  pkgs,
  config,
  lib,
  ...
}: let
  symlink = config.lib.file.mkOutOfStoreSymlink;
  inherit (config.home) homeDirectory;

  # Cross-platform files (work fine on both NixOS and nix-darwin).
  commonFiles = {
    "Work/proj".source = symlink "${homeDirectory}/Sync/Projects";
    "Work/wiki".source = symlink "${homeDirectory}/Sync/Documents/Wiki";
    "Work/tmp/.keep".source = lib.toFile "keep" "";
    ".ssh/socket/.keep".source = lib.toFile "keep" "";
    ".config/helix/config.toml".text = ''
      # System clipboard
      p = "paste_clipboard_after"
      P = "paste_clipboard_before"
      y = "yank_to_clipboard"
      Y = "yank_joined_to_clipboard"
      R = "replace_selections_with_clipboard"
      d = ["yank_to_clipboard", "delete_selection_noyank"]
    '';
  };

  # Linux-only files: the standard XDG directory symlinks (on macOS these
  # collide with Finder/iCloud-managed ~/Desktop, ~/Documents, etc.) and,
  # when the evaluating tree declares the input, the nix-wallpaper desktop
  # background.
  linuxFiles =
    {
      Pictures.source = symlink "${homeDirectory}/Sync/Pictures";
      Documents.source = symlink "${homeDirectory}/Sync/Documents";
      Desktop.source = symlink "${homeDirectory}/Sync/Desktop";
      Videos.source = symlink "${homeDirectory}/Sync/Videos";
      Music.source = symlink "${homeDirectory}/Sync/Music";
      Templates.source = symlink "${homeDirectory}/Sync/Templates";
    }
    // lib.optionalAttrs (pkgs ? nix-wallpaper) {
      ".local/share/wallpapers/current.png".source = "${
        (pkgs.nix-wallpaper.override {
          preset = "gruvbox-dark";
          logoSize = 10;
        })
      }/share/wallpapers/nixos-wallpaper.png";
    };
in {
  home = {
    inherit stateVersion;
    enableDebugInfo = true;
    shell = {
      enableBashIntegration = true;
      enableNushellIntegration = true;
    };
    shellAliases = {
      xopen =
        if pkgs.stdenv.hostPlatform.isDarwin
        then "open"
        else "xdg-open";
      diff = "batdiff";
      git = "git-jj-wrapper";
      ga = "jj file track";
      gc = "jj commit";
      gcm = "jj commit -m";
      gca = "jj describe";
      gcn = "jj commit";
      gcp = "jj duplicate";
      gd = "jj diff";
      gf = "jj git fetch";
      gl = "jj log";
      glg = "jj log";
      gpl = "jj git fetch";
      gps = "jj git push";
      gpf = "jj git push";
      gr = "jj rebase -d";
      gri = "jj rebase -d";
      grc = "jj rebase --skip-emptied";
      gm = "jj new";
      gs = "jj status";
      gsh = "jj new";
      gsha = "jj edit";
      gsw = "jj new";
      gundo = "jj undo";
      gbm = "gh pr comment --body 'bors merge'";
      gbc = "gh pr comment --body 'bors cancel'";
      gpc = "gh pr create --draft --fill";
      gpv = "gh pr view --web";
      du = "dust";
      cat = "prettybat";
      find = "fd";
      grep = "rg";
      man = "tldr";
      top = "btm";
      cd = "y";
      bg = "pueue";
      ping = "gping";
      time = "hyperfine";
      zed = "zeditor";
      optpng = "oxipng";
      firefox-dev = "firefox -start-debugger-server 6000 -P dev http://localhost:3000";
      zen-dev = "zen -start-debugger-server 6000 -P dev http://localhost:3000";
    };
    sessionVariables =
      {
        EDITOR = "vi";
        VISUAL = "vi";
        BATDIFF_USE_DELTA = "true";
        PYTHON_HISTORY = "~/.local/share/python/history";
        GRANTED_ALIAS_CONFIGURED = "true";
        RTK_TELEMETRY_DISABLED = "1";
      }
      // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        PROTON_ENABLE_WAYLAND = "1";
      };
    file = commonFiles // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux linuxFiles;
  };
}
