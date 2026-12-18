#!/bin/sh
# commedit plugin — PostToolUse hook after file edits and shell commands: have
# the comm(ed)it window Claude works beside catch up with the files on disk and
# with git, so the user sees the change right away.
#
# Only a window's agent terminal sets COMMEDIT_UI_SOCKET; anywhere else this
# costs one sh exec. `commedit-mcp --ui-refresh` prints nothing and gives up
# within 2 seconds; the hook always succeeds.
[ -n "${COMMEDIT_UI_SOCKET-}" ] || exit 0
sh "$(dirname -- "$0")/../bin/launch.sh" --ui-refresh 2>/dev/null
exit 0
