# luadbg

Lua 5.4 debugger core for IntelliJ-EmmyLua. It is written in Rust and speaks the Emmy protocol, so the IDE needs no changes.
Target: **Unity Editor + xLua (Lua 5.4.1, C build)**, macOS arm64/x86_64 (Windows planned).

- Does not modify or rebuild xlua: at runtime it resolves the `lua_*` symbols from the already-loaded `xlua*.bundle` (`dlopen(RTLD_NOLOAD)` + `dlsym`).
- `lua_Debug` is laid out with `LUA_IDSIZE=120`, matching the target xLua build. This is checked at compile time with const asserts, by the C layout probe test, and by a runtime self-check (canary). If the check fails, luadbg disables itself instead of crashing.
- With no IDE connected, or no breakpoints, the hook is not installed at all, so there is zero overhead. luadbg never overrides a hook someone else installed (e.g. the xLua profiler).
- Works only in the Editor and is never included in a player build.

## Build

```bash
cd native/luadbg
scripts/build-mac-universal.sh                                       # → target/universal/luadbg.dylib
scripts/build-mac-universal.sh /path/to/unity-project/Assets/Plugins/Editor   # build and copy into the project
```

Tests (the vendored Lua 5.4.1 with LUA_IDSIZE=120 is compiled statically, and a mock IDE drives breakpoints, stepping and reconnects):

```bash
cargo test --features test-lua
```

## Unity integration

1. Copy `luadbg.dylib` to `Assets/Plugins/Editor/`. In its Inspector, select only **Editor** and set CPU to **Any CPU**.
2. Copy [`unity/LuaDebugBridge.cs`](unity/LuaDebugBridge.cs) to an Editor-compiled location in your Unity project (it is wrapped entirely in `#if UNITY_EDITOR`).
3. After initializing your `LuaEnv`, attach the debugger to its `lua_State` pointer:

   ```csharp
   #if UNITY_EDITOR
   LuaDebugBridge.TryAttach(_luaEnv.L);
   #endif
   ```

> [!NOTE]
> Unity does not unload native plugins. After replacing `luadbg.dylib`, **restart the Unity Editor**.
> If the file was downloaded instead of built locally, run `xattr -d com.apple.quarantine luadbg.dylib` first.

## IDE

1. Open the Lua root directory (`<project>/<LuaPath>`, the parent of `Game/`).
2. Run/Debug Configurations → **Lua Engine Debugger** (listens on `127.0.0.1:9966` persistently across reconnects).
   *(With an older plugin build, use **Emmy Debugger(NEW)** → `Tcp ( Debugger connect IDE )`, host `localhost`, port `9966`.)*
3. Click Debug, then press Play in Unity. Start order does not matter: luadbg retries every second and the IDE keeps listening across Play-mode restarts.

Supported:
- Line breakpoints, conditional breakpoints, log points with `{expr}` interpolation (`{{` / `}}` escape)
- Call stack, locals, upvalues, table & metatable expansion (`cacheId`, never invokes `__index`/`__tostring`), xLua C# type names (`__name`), Watch / Evaluate Expression
- Adaptive `CALL | RET` + per-frame `LINE` hook (no line-hook overhead in files without breakpoints; zero hook when no IDE/breakpoints)
- Coroutines: `coroutine.resume` / `coroutine.wrap` hook propagation (works even for coroutines created before connecting or suspended at `yield`), coroutine-aware Step Into / Over / Out across `yield` and coroutine finish
- Pause, Stop / Detach, persistent server listening & reconnect, Play-mode state re-attach

Planned (P4): Windows build, `setValue`, hit-count conditions.

## Chunk name → file mapping

| How the chunk is loaded | chunkname | Matching |
|---|---|---|
| `require "Game.UI.MainView"` | `@Game.UI.MainView` | `game/ui/mainview` |
| `import` / `DoString(.., "Game.UI.MainView")` | `Game.UI.MainView` | same as above |
| Absolute or relative path | `@.../Game/UI/MainView.lua` | segment-by-segment suffix match |

A breakpoint matches the chunk with the longest suffix match on the absolute path the IDE sends, compared case-insensitively.
