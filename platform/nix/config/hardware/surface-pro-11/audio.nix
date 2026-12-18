# Surface Pro 11 speakers and microphones.
#
# Nothing here patches a driver.  Linux 7.0's Denali devicetree already declares
# the sound card, the WSA and VA DAI links, both WSA8845 amplifiers and the DMIC
# pinctrl, and points remoteproc at exactly the ADSP images firmware.nix
# installs.  The AudioReach topology the card asks for by name comes with
# linux-firmware, which firmware.nix installs too.  Two things are missing, both
# in userspace:
#
#   a UCM profile, from pkgs/alsa-ucm-conf-surface-pro-11.nix;
#   somebody to open the speaker PCM first, scripts/wsa-routing.nu.
#
# Derived throughout from ooaklee/linux-surface-pro-11-oe, which is where this
# was worked out on the machine; each file names the part it came from.
#
# Set expectations before switching: speakers are usable rather than good, and
# capture is thin even with the 2.4 MHz DMIC clock mainline sets since 7.3.  The
# headphone jack and DisplayPort audio are not wired up at all, because mainline's
# devicetree declares no DAI link for either.
{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.hardware.surfacePro11;

  # snd_card_set_id truncates the devicetree `model`,
  # "X1E80100-Microsoft-Surface-Pro-11", to 15 alphanumerics.
  card = "X1E80100Microso";

  applyRoute = "${lib.getExe pkgs.nushell} ${./scripts/wsa-routing.nu} ${card}";
in {
  options.hardware.surfacePro11.audio = {
    enable = lib.mkEnableOption "audio support on the Surface Pro 11";
  };

  config = lib.mkIf (cfg.enable && cfg.audio.enable) {
    assertions = [
      {
        assertion = cfg.firmware.enable;
        message = ''
          Audio support on the Surface Pro 11 requires firmware: the audio DSP
          runs qcadsp8380.mbn and adsp_dtb.mbn, and without remoteproc bringing
          it up there is no AudioReach to load a topology into.
        '';
      }
    ];

    # Not an alsa-ucm-conf overlay, which would rebuild alsa-lib and every
    # aarch64 package that links it for two configuration files.  pam_env
    # applies this to the systemd-user session too, so PipeWire sees the same
    # tree as an alsaucm run by hand to check on it.
    environment.sessionVariables.ALSA_CONFIG_UCM2 = "${pkgs.alsa-ucm-conf-surface-pro-11}/share/alsa/ucm2";

    # Every diagnostic in the files here is an alsa-utils command.
    environment.systemPackages = [pkgs.alsa-utils];

    systemd.services.surface-pro-11-wsa-routing = {
      description = "Surface Pro 11 speaker route";
      # Ordering alone is not enough, hence the polling in the script:
      # sound.target is reached before this late-probing card exists.  The
      # alsa-restore pair is here so that its register writes land before the
      # route rather than during it, on the systems that run them.
      after = ["sound.target" "alsa-restore.service" "alsa-state.service"];
      wants = ["sound.target"];
      before = ["display-manager.service"];
      wantedBy = ["multi-user.target"];
      # Boot only. After it the sound server holds PCM0 and the script
      # refuses a route in use, yet a switch restarts a changed unit and
      # starts every unit multi-user.target wants that is not active.
      restartIfChanged = false;
      path = [pkgs.alsa-utils pkgs.coreutils];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecCondition = "${lib.getExe pkgs.nushell} ${./scripts/wsa-routing.nu} booting";
        # A backstop over the script's own budgets, not the working limit.
        # Ordering the greeter after this means every second spent failing
        # here is a second of black screen.
        TimeoutStartSec = "2min";
        ExecStart = applyRoute;
      };
    };

    # The same route again after resume, because the DSP comes back with its
    # graph torn down and AudioReach fixes the front-end to back-end
    # connection at the next open, whoever gets there: the amplifiers then
    # spend the rest of the session on a bus the DSP never configured.
    # after/wantedBy as NixOS' own post-resume.service has them, there being
    # no post-resume.target here.
    #
    # No RemainAfterExit, unlike the boot unit, or the second resume finds
    # the unit active and does nothing. The script applies nothing until it
    # has seen PCM0 free, so a resume with audio playing gives up rather than
    # half-writing the route.
    systemd.services.surface-pro-11-wsa-routing-resume = {
      description = "Surface Pro 11 speaker route, after resume";
      after = ["suspend.target" "hibernate.target" "hybrid-sleep.target"];
      wantedBy = ["suspend.target" "hibernate.target" "hybrid-sleep.target"];
      path = [pkgs.alsa-utils pkgs.coreutils];
      serviceConfig = {
        Type = "oneshot";
        TimeoutStartSec = "2min";
        ExecStart = applyRoute;
      };
    };
  };
}
