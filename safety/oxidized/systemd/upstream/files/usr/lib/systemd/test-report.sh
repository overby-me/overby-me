#!/bin/bash
# Prints the outcome where the host can see it, and the journal on failure.
result="${SERVICE_RESULT:-unknown}"
if [[ -e /skipped ]]; then
    echo "test-report: skip reason: $(</skipped)" >/dev/console
fi
if [[ "$result" != success && -e /dev/hvc1 ]]; then
    journalctl --sync
    journalctl -b --no-pager -o short-monotonic >/dev/hvc1
    systemctl list-units --all --no-pager >/dev/hvc1
fi
echo "TEST-RESULT: $result (${EXIT_CODE:-none}/${EXIT_STATUS:-none})" >/dev/console
