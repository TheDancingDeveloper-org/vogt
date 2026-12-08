# Input-box fixtures (WI-5311)

Raw PTY output of Claude Code 2.1.322 at 100x30, captured on 2026-12-08 by
spawning `claude` in a PTY and recording what it wrote. Nothing was submitted.

- `claude-code-2.1.322-suggestion.bin`: the idle box, holding Claude Code's
  dim (SGR 2) placeholder `Try "…"`.
- `claude-code-2.1.322-draft.bin`: the same session after `draft text here`
  was typed without Enter: plain cells.
- `claude-code-2.1.322-empty.bin`: the draft capture with the prompt row
  erased after the glyph (`ESC[27;3H ESC[K`): the box with nothing in it.

`screen::prompt_input` classifies each; see its tests in `src/screen.rs`.
