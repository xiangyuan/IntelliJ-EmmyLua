/* Reports the real lua_Debug layout as compiled from the vendored Lua 5.4.1 headers. */
#include <stddef.h>
#include "lua.h"

int luadbg_test_layout(int *out) {
    out[0] = (int)sizeof(lua_Debug);
    out[1] = (int)offsetof(lua_Debug, i_ci);
    out[2] = (int)offsetof(lua_Debug, short_src);
    out[3] = (int)LUA_IDSIZE;
    out[4] = (int)offsetof(lua_Debug, srclen);
    out[5] = (int)offsetof(lua_Debug, currentline);
    return 6;
}
