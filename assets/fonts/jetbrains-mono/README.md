# JetBrains Mono

Every build embeds these four faces and registers them at startup, so code,
diffs and hashes use the same monospace font on macOS and Linux. GPUI's Linux
text system matches family names exactly and does not consult fontconfig
aliases, so the family is registered rather than looked up. Code text turns the
font's programming ligatures (`calt`) off, so `->`, `!=` and `--` show as typed.

- Version: JetBrains Mono 2.304 (`fonts/ttf/`), unmodified.
- Source: `https://github.com/JetBrains/JetBrainsMono/releases/download/v2.304/JetBrainsMono-2.304.zip`
  (sha256 `6f6376c6ed2960ea8a963cd7387ec9d76e3f629125bc33d1fdcd7eb7012f7bbf`).
- License: SIL Open Font License 1.1, copyright 2020 The JetBrains Mono Project
  Authors, preserved in
  [`docs/licenses/assets/jetbrains-mono-OFL.txt`](../../../docs/licenses/assets/jetbrains-mono-OFL.txt)
  and copied into every package's notices. Bundling with software is allowed and
  the fonts may not be sold by themselves.

| File | sha256 |
| --- | --- |
| `JetBrainsMono-Regular.ttf` | `a0bf60ef0f83c5ed4d7a75d45838548b1f6873372dfac88f71804491898d138f` |
| `JetBrainsMono-Bold.ttf` | `5590990c82e097397517f275f430af4546e1c45cff408bde4255dad142479dcb` |
| `JetBrainsMono-Italic.ttf` | `9d0a1f7a708e6af183f1193b7e81d40da294f5c67682c085d8401c60aac8ded4` |
| `JetBrainsMono-BoldItalic.ttf` | `4039d5ce0ed225bf9c8b2c8c6436290ae2f356b7e90d70fa666227238324aa3b` |
