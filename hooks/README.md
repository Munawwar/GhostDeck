# GhostDeck Agent Hooks

These templates wire supported coding-agent hook systems into GhostDeck session
restore tracking and desktop notifications. In a tab where Claude Code's hooks
are active, GhostDeck replaces its generic built-in notification with one showing
Claude's last message, without changing Claude's own settings. They are intentionally limited to Codex, Claude Code, Gemini
CLI, and Antigravity CLI (`agy`) until the OpenCode hook path is ready.

On the next launch, GhostDeck types the agent's resume command (e.g.
`claude --resume <id>`) into the restored tab once its shell shows a prompt. If
you quit the agent (`/exit`), it still comes back as long as you left that tab
alone; running any other command there makes GhostDeck forget the session.
Restore needs Ghostty's shell integration (on by default); without it, tabs
reopen as plain shells.

The preferred install path is the CLI installer:

```bash
ghostdeck hooks setup
```

That writes the equivalent configuration into each agent's user config:

| Agent | Destination |
|---|---|
| Codex | `$CODEX_HOME/hooks.json` or `~/.codex/hooks.json` |
| Claude Code | `$CLAUDE_CONFIG_DIR/settings.json` or `~/.claude/settings.json` |
| Gemini CLI | `~/.gemini/settings.json` |
| Antigravity CLI | `~/.gemini/config/hooks.json` (a hook named `ghostdeck`) |

Use the files in this directory as canonical examples when reviewing or
manually repairing an agent config:

- `codex-hooks.json`
- `claude-settings.json`
- `gemini-settings.json`
- `agy-hooks.json`

Each command calls `ghostdeck --json hooks <agent> <event>` and is guarded by a
per-agent disable variable:

```bash
GHOSTDECK_CODEX_HOOKS_DISABLED=1
GHOSTDECK_CLAUDE_HOOKS_DISABLED=1
GHOSTDECK_GEMINI_HOOKS_DISABLED=1
GHOSTDECK_AGY_HOOKS_DISABLED=1
```

## Antigravity CLI notes

`agy` reports less than Claude Code, so GhostDeck only uses what it sends
reliably:

- It has no quit or "needs permission" event, so there is no permission
  notification. GhostDeck instead treats an agent whose process is gone as
  quit (this also covers any agent that crashed or was killed).
- `SessionStart` only fires on a new conversation's first prompt, so the
  session is also recorded from `PreInvocation`.
- `PreToolUse` is deliberately not hooked: `agy` denies the tool call when a
  hook returns no decision.
