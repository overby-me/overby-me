{
  name = "08-INITRD";
  # Skipped while the bash stage-1 initrd left InitRDTimestampMonotonic at 0.
  # nixpkgs 26.11 removed that initrd, so stage 1 now runs upstream systemd;
  # whether this still skips is unverified. See ../docs/TEST-OVERRIDES.md.
  expectedSkip = true;
}
