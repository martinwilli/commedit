#!/bin/sh
# commedit plugin — UserPromptSubmit hook: tell Claude what the comm(ed)it
# window it works beside shows (the selected commits, the text selected in
# the message or diff, unsaved edits).
#
# Only a window's agent terminal sets COMMEDIT_UI_SOCKET; anywhere else this
# costs one sh exec. `commedit-mcp --ui-context` prints one compact line (the
# plain stdout of a UserPromptSubmit hook is added to the prompt's context), or
# nothing when the window can't be asked, and gives up within 2 seconds. The
# hook always succeeds, so it can never hold up or block a prompt.
[ -n "${COMMEDIT_UI_SOCKET-}" ] || exit 0
sh "$(dirname -- "$0")/../bin/launch.sh" --ui-context 2>/dev/null
exit 0
