# Vendored Lua 5.4.1 (test only)

`lua-5.4.1/src` is the official upstream Lua 5.4.1 source (`lua-5.4.1.tar.gz` from lua.org),
minus `lua.c`, `luac.c`, `Makefile`, and `lua.hpp`, with only `LUA_IDSIZE` set to `120` in
`luaconf.h` to match the target xLua build configuration.

- It is compiled **only** with `cargo test --features test-lua`; the shipped `luadbg` plugin never
  links Lua and instead resolves the API from the already-loaded xLua module at runtime.

Lua is Copyright (C) 1994-2020 Lua.org, PUC-Rio, MIT license (see the notice at the end of `lua.h`).
