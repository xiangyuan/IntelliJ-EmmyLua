# `emmy_luals` — Rust Language Server & Offline Static Intelligence Engine

`native/luals` is the Rust static analysis and LSP engine for IntelliJ-EmmyLua, built on:
- [`emmylua_code_analysis`](https://crates.io/crates/emmylua_code_analysis) (flow-sensitive typing, metatable inference, generics, 50+ diagnostics)
- [`emmylua_ls`](https://crates.io/crates/emmylua_ls) (full LSP 3.17 server with completion, auto-require, inlay hints, hover, go-to-definition, references, rename, call hierarchy, semantic tokens, formatting)
- [`emmylua_parser`](https://crates.io/crates/emmylua_parser) (lossless Lua 5.1–5.5 / LuaJIT parser)
- [`hao`](https://crates.io/crates/hao) (MIT-licensed pure-Rust ECMA-335 `.NET DLL` metadata reader)

## Built-in Offline Extensions (Zero Debug, Zero Manual Annotations)

1. **Cross-File OOP & Mixin Synthesizer (`oop_synth.rs`)**:
   - Recognizes unannotated `class("Dog", Animal)`, `BaseClass(...)`, `Class(...)`, `Super:extend()`, and idiomatic `M.__index = M` classes, aggregating split-file methods & `self.<field>` definitions across the entire workspace.
2. **Call-Site & Duck-Typing Parameter Inference (`static_infer.rs`)**:
   - Infers unannotated method parameters from workspace call sites in a fast pure-AST pass, and falls back to usage-based structural/duck-typing matching (`unit:Move()` + `unit.speed`) when a method has no callers yet.
3. **Configurable String-Key Framework Rules (`string_rules.rs`)**:
   - Synthesizes literal-key overloads for framework locators (`GetMgr("Bag") -> BagManager`, `UIMgr:Open("MainPanel") -> MainPanel`, `Event.Emit(...)`), configurable via `.emmy/rules.json`.
4. **Offline `.NET DLL` + C# Source Indexer (`dotnet_meta.rs` + `unity_scan.rs`)**:
   - Automatically locates enclosing Unity project roots (up to 4 parent directories when opening a Lua subfolder such as `Product/Lua`), parsing `Library/ScriptAssemblies/*.dll`, project plugin DLLs, and local Unity Managed DLLs directly in Rust (no Unity Editor or .NET SDK required), cross-linked with `.cs` source line numbers for direct Ctrl+Click Go-To-Definition to `.cs` files.
5. **Protocol Indexer (`proto_scan.rs`)**:
   - Offline `.proto` (proto2/proto3) & `.sproto` parser emitting message/enum classes and typed `pb.decode` / `pb.encode` overloads with direct `.proto` Go-To-Definition.
6. **Config Table Schema Indexer (`config_scan.rs`)**:
   - Infers `Cfg.<Table>Row` schemas & sample IDs from exported Lua config tables, JSON, and CSV files.
7. **Unity `.prefab` YAML UI Tree Scanner (`prefab_scan.rs`)**:
   - Reconstructs `Transform` / `RectTransform` node paths and attached components (`Button`, `TMP_Text`, `Image`, custom `MonoBehaviour`), generating typed `FindUI("Root/Btn_Start")` overloads and direct `.prefab` Go-To-Definition.
8. **Team-Shared Offline Runtime Snapshot (`runtime_snapshot.rs`)**:
   - Consumes `.emmy/runtime-snapshot.json` (merged from CI or teammates via `emmy_luals merge-snapshot`) as fallback type metadata with zero local debugging required.
9. **Cross-Language Source Index (`source_index.rs`)**:
   - Emits `-- @emmy-source: <rel>:<line>` markers and `.emmy/generated/source_index.json` so IntelliJ transparently redirects Go-To-Definition from generated `.d.lua` stubs directly into real `.cs`, `.lua`, `.lua.txt`, `.proto`, `.prefab`, and config files.

## Subcommands

```bash
# Default: run Language Server over stdio (used by IntelliJ Platform 2026.2/2026.3 native LSP)
emmy_luals --editor intellij

# Inspect workspace & generate recommended .emmyrc.json
emmy_luals detect /path/to/workspace --include-emmyrc

# Synchronize all offline metadata stubs & source_index.json into .emmy/generated
emmy_luals sync-meta /path/to/workspace

# Merge a CI/teammate runtime snapshot into .emmy/runtime-snapshot.json
emmy_luals merge-snapshot /path/to/workspace /path/to/ci_snapshot.json
```
