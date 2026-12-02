# luadbg

Lua 5.4 debugger core for IntelliJ-EmmyLua. Written in Rust and speaking the Emmy protocol (plus P4 extensions for `setValue`, `hitCondition`, and xLua C# object inspection).
Target: **Unity Editor + xLua (Lua 5.4.1, C build)**, macOS arm64/x86_64 and Windows x86_64.

- Does not modify or rebuild xlua: at runtime it resolves the `lua_*` (and optional `xlua_tocsobj_safe`) symbols from the already-loaded `xlua*.bundle` / `xlua*.dll` (`dlopen(RTLD_NOLOAD)` + `dlsym` on macOS, `GetModuleHandleW` / `CreateToolhelp32Snapshot` + `GetProcAddress` on Windows).
- `lua_Debug` is laid out with `LUA_IDSIZE=120`, matching the target xLua build. This is checked at compile time with const asserts, by the C layout probe test, and by a runtime self-check (canary). If the check fails, luadbg disables itself instead of crashing.
- With no IDE connected, or no breakpoints, the hook is not installed at all, so there is zero overhead. luadbg never overrides a hook someone else installed (e.g. the xLua profiler).
- Pure Editor integration: lives entirely under `Editor/` and is never included in player builds.

## Build

macOS universal (`arm64` + `x86_64`):

```bash
cd native/luadbg
scripts/build-mac-universal.sh                                              # -> target/universal/luadbg.dylib
scripts/build-mac-universal.sh /path/to/unity-project/Assets/Plugins/Editor # build and copy into the project
```

Windows x64 (`luadbg.dll`):

```powershell
# Native on Windows (MSVC, static CRT):
cd native\luadbg
.\scripts\build-win-x64.ps1                                                 # -> target\windows-x64\luadbg.dll
.\scripts\build-win-x64.ps1 C:\path\to\unity-project\Assets\Plugins\Editor\x86_64
```

```bash
# Or cross-compile from macOS/Linux (requires mingw-w64):
cd native/luadbg
scripts/build-win-x64-cross.sh                                              # -> target/windows-x64/luadbg.dll
```

Tests (the vendored Lua 5.4.1 with LUA_IDSIZE=120 is compiled statically, and a mock IDE drives P0-P4 scenarios including breakpoints, stepping, coroutines, hit conditions, `setValue`, and C# userdata inspection):

```bash
cargo test --features test-lua
```

## Unity integration (zero runtime code changes)

1. Copy native binary into the Unity project:
   - macOS: `luadbg.dylib` -> `Assets/Plugins/Editor/` (Inspector: select only **Editor**, CPU **Any CPU**).
   - Windows: `luadbg.dll` -> `Assets/Plugins/Editor/x86_64/` (Inspector: select only **Editor**, CPU **x86_64**).
2. Copy [`unity/LuaDebugBridge.cs`](unity/LuaDebugBridge.cs) to any `Editor/` folder in the Unity project (e.g. `Assets/Editor/LuaDebugBridge.cs`).
3. Done — **no edits to `LuaModule.cs` or any runtime script are needed**. `[InitializeOnLoad]` automatically discovers `LuaModule.ExistingInstance.XLuaEnv.L` when entering Play Mode, registers the C# userdata inspector callback, and cleanly detaches on Exit Play Mode / Domain Reload.
   - Menu toggle: **Tools -> Lua Debugger -> Enabled** (persisted via `EditorPrefs`).
   - Status diagnostics: **Tools -> Lua Debugger -> Log Status**.

> [!NOTE]
> Unity does not unload native plugins. After replacing `luadbg.dylib` / `luadbg.dll`, **restart the Unity Editor**.
> On macOS, if the file was downloaded instead of built locally, run `xattr -d com.apple.quarantine luadbg.dylib` first.

## IDE

1. Open the Lua root directory (`<project>/<LuaPath>`, the parent of `Game/`).
2. Run/Debug Configurations -> **Lua Engine Debugger** (listens on `127.0.0.1:9966` persistently across reconnects).
   *(With an older plugin build, use **Emmy Debugger(NEW)** -> `Tcp ( Debugger connect IDE )`, host `localhost`, port `9966`.)*
3. Click Debug, then press Play in Unity. Start order does not matter: luadbg retries every second and the IDE keeps listening across Play-mode restarts.

Supported:
- Line breakpoints, conditional breakpoints, **hit-count conditions** (`N`, `== N`, `>= N`, `> N`, `<= N`, `< N`, `% N` via breakpoint properties panel), log points with `{expr}` interpolation (`{{` / `}}` escape)
- Call stack, locals, upvalues, table & metatable expansion (`cacheId`, never invokes `__index`/`__tostring`), **xLua C# userdata reflection expansion** (fields, safe properties, `IList`/`Array`/`IDictionary`, destroyed `UnityEngine.Object` detection, nested C# object expansion), Watch / Evaluate Expression
- **Set Value** (`F2` / right-click -> Set Value on locals, upvalues, and Lua table entries, plus Watch statement write-back)
- Adaptive `CALL | RET` + per-frame `LINE` hook with zero-allocation line-hook fast path (no line-hook overhead in files without breakpoints; zero hook when no IDE/breakpoints)
- Coroutines: `coroutine.resume` / `coroutine.wrap` hook propagation (works even for coroutines created before connecting or suspended at `yield`), coroutine-aware Step Into / Over / Out across `yield` and coroutine finish
- Pause, Stop / Detach, persistent server listening & reconnect, Play-mode state re-attach

## Chunk name → file mapping

| How the chunk is loaded | chunkname | Matching |
|---|---|---|
| `require "Game.UI.MainView"` | `@Game.UI.MainView` | `game/ui/mainview` |
| `import` / `DoString(.., "Game.UI.MainView")` | `Game.UI.MainView` | same as above |
| Absolute or relative path | `@.../Game/UI/MainView.lua` | segment-by-segment suffix match |

A breakpoint matches the chunk with the longest suffix match on the absolute path the IDE sends, compared case-insensitively.
