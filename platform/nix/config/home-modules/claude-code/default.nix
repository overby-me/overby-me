{
  pkgs,
  config,
  lib,
  ...
}: let
  # RTK hook script path (managed via home.file)
  rtkHookPath = "${config.home.homeDirectory}/.claude/hooks/rtk-rewrite.sh";

  # The vendored set, whose README says where the skills came from. A file
  # there is documentation about the set rather than a skill, so only
  # directories count.
  #
  # Installed to two prefixes because no single one reaches every agent:
  # Claude Code reads `~/.claude/skills` alone, Zed reads `~/.agents/skills`
  # alone, and OpenCode reads both. The duplicate that would give OpenCode is
  # suppressed by `OPENCODE_DISABLE_CLAUDE_CODE_SKILLS`, set in the opencode
  # module, so each agent sees every skill exactly once.
  skillsFor = prefix: let
    dir = ./skills/vendored;
  in
    lib.mapAttrs' (name: _:
      lib.nameValuePair "${prefix}/${name}" {source = dir + "/${name}";})
    (lib.filterAttrs (_: type: type == "directory") (lib.readDir dir));

  vendoredSkills = skillsFor ".claude/skills" // skillsFor ".agents/skills";

  inherit (pkgs.pkgsUnstable) rtk;

  # Thin delegating hook script — all rewrite logic lives in `rtk rewrite`.
  rtkRewriteHook = pkgs.writeShellScript "rtk-rewrite.sh" ''
    # rtk-hook-version: 3
    # RTK Claude Code hook — rewrites commands to use rtk for token savings.
    # Requires: rtk >= 0.23.0, jq
    #
    # Exit code protocol for `rtk rewrite`:
    #   0 + stdout  Rewrite found, no deny/ask rule matched -> auto-allow
    #   1           No RTK equivalent -> pass through unchanged
    #   2           Deny rule matched -> pass through
    #   3 + stdout  Ask rule matched -> rewrite but let Claude Code prompt

    if ! command -v ${pkgs.jq}/bin/jq &>/dev/null && ! command -v jq &>/dev/null; then
      echo "[rtk] WARNING: jq is not installed. Hook cannot rewrite commands." >&2
      exit 0
    fi
    JQ="${pkgs.jq}/bin/jq"

    if ! command -v ${rtk}/bin/rtk &>/dev/null && ! command -v rtk &>/dev/null; then
      echo "[rtk] WARNING: rtk is not installed or not in PATH. Hook cannot rewrite commands." >&2
      exit 0
    fi
    RTK="${rtk}/bin/rtk"

    INPUT=$(cat)
    CMD=$(echo "$INPUT" | "$JQ" -r '.tool_input.command // empty')

    if [ -z "$CMD" ]; then
      exit 0
    fi

    # Delegate all rewrite + permission logic to the Rust binary.
    REWRITTEN=$("$RTK" rewrite "$CMD" 2>/dev/null)
    EXIT_CODE=$?

    case $EXIT_CODE in
      0)
        # Rewrite found, no permission rules matched — safe to auto-allow.
        [ "$CMD" = "$REWRITTEN" ] && exit 0
        ;;
      1)
        # No RTK equivalent — pass through unchanged.
        exit 0
        ;;
      2)
        # Deny rule matched — let Claude Code's native deny rule handle it.
        exit 0
        ;;
      3)
        # Ask rule matched — rewrite the command but do NOT auto-allow.
        ;;
      *)
        exit 0
        ;;
    esac

    ORIGINAL_INPUT=$(echo "$INPUT" | "$JQ" -c '.tool_input')
    UPDATED_INPUT=$(echo "$ORIGINAL_INPUT" | "$JQ" --arg cmd "$REWRITTEN" '.command = $cmd')

    if [ "$EXIT_CODE" -eq 3 ]; then
      "$JQ" -n \
        --argjson updated "$UPDATED_INPUT" \
        '{
          "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": $updated
          }
        }'
    else
      "$JQ" -n \
        --argjson updated "$UPDATED_INPUT" \
        '{
          "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": "RTK auto-rewrite",
            "updatedInput": $updated
          }
        }'
    fi
  '';

  # RTK awareness markdown for Claude Code agents
  rtkAwarenessMd = pkgs.writeText "RTK.md" ''
    # RTK - Rust Token Killer

    **Usage**: Token-optimized CLI proxy (60-90% savings on dev operations)

    ## Meta Commands (always use rtk directly)

    ```bash
    rtk gain              # Show token savings analytics
    rtk gain --history    # Show command usage history with savings
    rtk discover          # Analyze Claude Code history for missed opportunities
    rtk proxy <cmd>       # Execute raw command without filtering (for debugging)
    ```

    ## Installation Verification

    ```bash
    rtk --version         # Should show: rtk X.Y.Z
    rtk gain              # Should work (not "command not found")
    which rtk             # Verify correct binary
    ```

    ## Hook-Based Usage

    All other commands are automatically rewritten by the Claude Code hook.

    **rtk compresses output.** When a count, an exact listing, or completeness
    matters, use `rtk proxy <cmd>` or the raw command; compressed output has
    misreported counts before.

    ## Long-Running Nix Commands

    **Never leave a background nix evaluation running when a session ends;
    stop it or wait for it.** An orphaned whole-tree eval OOM-killed a machine
    on 2026-08-19. Prefer bounded tools (`just check`) over raw whole-tree
    evaluation.

    ## Writing Style

    **Never use em dashes (`—`) in any output, commit messages, code comments, or
    documentation.** Rewrite the sentence, or use a comma, colon, parentheses, or a
    period instead.

    ## Code Comments

    **Every comment must pass the deepcomment test: could a competent reader
    derive it from the code? Then delete it.** Keep only why-not-what,
    contracts, and warnings, in 1-3 lines; a comment must never outweigh the
    code it describes. After writing or editing comments, run the
    `deepcomment` skill over the changes before committing.

    ## Writing for Human Readers

    **Load the `change-summary` skill before writing an MR or PR description,
    and the `shorten` skill before posting a review reply or comment.** Both
    are easy to skip, because a request phrased as "update the MR text" does
    not obviously name either skill. Skipping them produces the prose they
    exist to prevent: an implementation narrative where the reviewer wanted a
    summary of interfaces.

    Both skills cap length, and a cap is only enforced if it is measured, so
    count the draft against the cap before sending rather than estimating.

    ## Shell

    **Commands most likely run in [nushell](https://www.nushell.sh/), not bash/POSIX sh.**
    Nushell is the configured default shell (`$env.SHELL = nu`). Its syntax differs
    from POSIX shells, so:

    - Set environment variables with `$env.VAR = "value"`, not `VAR=value` or `export`.
    - There are no `&&`/`||` shell operators; use `;` to sequence and nushell's own
      logic (`if`, `try`/`catch`) for conditionals.
    - Command substitution is `(cmd)`, not `$(cmd)` or backticks.
    - Glob/redirection and quoting rules differ from bash.
    - Prefer nushell pipelines and built-ins (`ls`, `where`, `get`, `to json`, ...)
      over POSIX idioms.
    - If you need POSIX syntax, invoke it explicitly, e.g. `bash -c "..."`.

    ## Version Control

    **Always use `jj` (Jujutsu) instead of `git` for all VCS operations.**

    ```bash
    jj status             # Working copy status
    jj log                # Commit log
    jj diff               # Show changes
    jj commit -m "msg"    # Finalize current change and start a new one on top
    jj describe -m "msg"  # Only to amend a description (does NOT finalize)
    jj bookmark set <name> -r @-  # Set bookmark (like a branch)
    jj git push           # Push to remote
    jj git fetch          # Fetch from remote
    ```

    **Always finish work by committing it. Prefer `jj commit -m "msg"` over
    `jj describe -m "msg"`.** `jj commit` sets the description and creates a new
    empty change on top in one step, so the finished work is actually committed and
    not left in the working copy. Only use `jj describe` to fix an existing change's
    description without finalizing it. Never end a task leaving completed changes
    uncommitted.

    **Never push directly to the default branch (`main`/`master`) unless the user explicitly asks.**
    Create a feature bookmark and push that instead:

    ```bash
    jj bookmark create my-feature -r @
    jj git push --bookmark my-feature
    ```
  '';

  inherit (pkgs.stdenv.hostPlatform) isDarwin;

  # Desktop notification, platform-appropriate: notify-send needs a Linux
  # notification daemon; darwin uses the built-in osascript.
  notify = message:
    if isDarwin
    then ''/usr/bin/osascript -e 'display notification "${message}" with title "Claude Code"' ''
    else "${pkgs.libnotify}/bin/notify-send 'Claude Code' '${message}'";

  # Play a notification sound: freedesktop sound-theme event via PipeWire
  # (pw-play) on Linux, built-in system sounds via afplay on darwin.
  playSound = {
    linux,
    darwin,
  }:
    if isDarwin
    then "/usr/bin/afplay /System/Library/Sounds/${darwin}"
    else "${pkgs.pipewire}/bin/pw-play ${pkgs.sound-theme-freedesktop}/share/sounds/freedesktop/stereo/${linux}";

  claudeSettingsJson = (pkgs.formats.json {}).generate "claude-settings.json" {
    hooks = {
      PreToolUse = [
        {
          matcher = "Bash";
          hooks = [
            {
              type = "command";
              command = rtkHookPath;
            }
          ];
        }
      ];
      Notification = [
        {
          matcher = "";
          hooks = [
            {
              type = "command";
              command = notify "Waiting for your input";
            }
            {
              type = "command";
              command = playSound {
                linux = "message.oga";
                darwin = "Ping.aiff";
              };
            }
          ];
        }
      ];
      Stop = [
        {
          matcher = "";
          hooks = [
            {
              type = "command";
              command = notify "Task completed";
            }
            {
              type = "command";
              command = playSound {
                linux = "complete.oga";
                darwin = "Glass.aiff";
              };
            }
          ];
        }
      ];
    };
  };

  settingsPath = "${config.home.homeDirectory}/.claude/settings.json";
  claudeMdPath = "${config.home.homeDirectory}/.claude/CLAUDE.md";
in {
  home = {
    file =
      {
        # RTK hook script (thin delegator → rtk rewrite)
        ".claude/hooks/rtk-rewrite.sh" = {
          source = rtkRewriteHook;
          executable = true;
        };

        # RTK awareness instructions for Claude Code agents
        ".claude/RTK.md".source = rtkAwarenessMd;
      }
      # Skills, by reading the directory rather than listing them: they arrive
      # as a set from one upstream, so naming each here would be a second list
      # to keep in step with the first.
      // vendoredSkills;
    # Copy settings.json and CLAUDE.md (not symlink) so Claude Code can write to them
    activation.claudeSettings = lib.hm.dag.entryAfter ["writeBoundary"] ''
      install -Dm644 ${claudeSettingsJson} ${settingsPath}

      # Ensure CLAUDE.md exists and contains @RTK.md reference
      mkdir -p "$(dirname "${claudeMdPath}")"
      if [ ! -f "${claudeMdPath}" ]; then
        echo "@RTK.md" > "${claudeMdPath}"
      elif ! grep -qF "@RTK.md" "${claudeMdPath}"; then
        printf '\n@RTK.md\n' >> "${claudeMdPath}"
      fi
    '';
  };
}
