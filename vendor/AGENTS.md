# Vendored dependencies

Vendored crates under `vendor/` are pinned via root [Cargo.toml](../Cargo.toml) `[patch.crates-io]` and audited by `scripts/dev/vendor_patch_audit.py`. Never copy GPL Zed editor code; test a vendored crate via `scripts/vendor-crate-test.sh vendor/<crate> [filter...]`.

| Dependency | Patch note |
| --- | --- |
| `accesskit_atspi_common` | [DIFFBREW-PATCH.md](accesskit_atspi_common/DIFFBREW-PATCH.md) |
| `accesskit_macos` | [DIFFBREW-PATCH.md](accesskit_macos/DIFFBREW-PATCH.md) |
| `accesskit_unix` | [DIFFBREW-PATCH.md](accesskit_unix/DIFFBREW-PATCH.md) |
| `gpui-base` | [DIFFBREW-PATCH.md](gpui-base/DIFFBREW-PATCH.md) |
| `gpui-component` | [DIFFBREW-PATCH.md](gpui-component/DIFFBREW-PATCH.md) |
| `gpui-pre-linux` | [DIFFBREW-PATCH.md](gpui-pre-linux/DIFFBREW-PATCH.md) |
| `gpui-pre-macos` | [DIFFBREW-PATCH.md](gpui-pre-macos/DIFFBREW-PATCH.md) |
| `gpui-pre-macros` | [DIFFBREW-PATCH.md](gpui-pre-macros/DIFFBREW-PATCH.md) |
| `gpui-pre-wgpu` | [DIFFBREW-PATCH.md](gpui-pre-wgpu/DIFFBREW-PATCH.md) |
| `mermaid-rs-renderer` | [DIFFBREW-PATCH.md](mermaid-rs-renderer/DIFFBREW-PATCH.md) |
