# rtk (token-saving command output)

Prefix shell commands with `rtk` (`rtk git status`, `rtk npm test`, `rtk grep`). No hook does this for you in cloud threads.
Re-run as `rtk bypass <cmd>` only when the condensed output is unusable.
If `rtk` is missing, run `sh .claude/setup-rtk.sh` once; if that fails, carry on without it.
