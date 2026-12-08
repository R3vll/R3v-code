# Provider logo assets — sync manifest

The 35 monochrome SVGs are **not** copied into this patch: they are
vendored trademarked marks, and the correct way to get them is to copy
them from upstream tag `v1.1.38`,
`src/cli/gui/ui/src/assets/providers/`, applying the NOTICE.md
preparation (remove `<title>`, `style`, `width`, `height` and
`fill="currentColor"`). The `providerIcons.ts` in this patch already
maps every provider id below to its slug; a missing file simply falls
back to the first-letter tile, so the set can land incrementally.

Files to sync (slug = filename without `.svg`):

- ai302.svg, alibaba.svg, anthropic.svg, azure.svg, baseten.svg,
  bedrock.svg, cerebras.svg, chutes.svg, claude.svg, cursor.svg,
  deepinfra.svg, deepseek.svg, fireworks.svg, gemini.svg,
  githubcopilot.svg, gmicloud.svg, google.svg, groq.svg,
  huggingface.svg, kimi.svg, lmstudio.svg, minimax.svg, mistral.svg,
  moonshot.svg, muse.svg, nebius.svg, nvidia.svg, ollama.svg,
  openai.svg, opencode.svg, openrouter.svg, perplexity.svg,
  together.svg, xai.svg, zai.svg

Also copy `NOTICE.md` (included in this patch, adapted) into the same
directory.

NOT copied, to be created for R3v-code (do not copy upstream's):

- `src/cli/gui/ui/src/assets/brand/r3vcode.svg` — the full-colour
  R3VCODE application mark shown for the own providers (`r3v-code`,
  `alphax-free`). Upstream's `../assets/brand/alphacode.svg` says
  ALPHACODE and must not be used.
