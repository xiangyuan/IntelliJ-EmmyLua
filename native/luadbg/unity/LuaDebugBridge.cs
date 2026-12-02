#if UNITY_EDITOR
// Editor-only bridge to luadbg (EmmyLua IntelliJ debugger core, Rust).
//
// Put luadbg.dylib (macOS) / luadbg.dll (Windows) in Assets/Plugins/Editor/ and set its import
// settings to "Editor" only. Then, after initializing your LuaEnv:
//
//     #if UNITY_EDITOR
//     LuaDebugBridge.TryAttach(_luaEnv.L);
//     #endif
//
// In the IDE, start an "Emmy Debugger(NEW)" configuration with
// "Tcp ( Debugger connect IDE )", host localhost, port 9966 (start it before or after Play;
// luadbg reconnects automatically). Without an IDE, the hook stays uninstalled (no overhead).
using System;
using System.Runtime.InteropServices;
using UnityEditor;
using UnityEngine;

namespace EmmyLua.Unity
{
    public static class LuaDebugBridge
    {
        private const string Dll = "luadbg";

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern int luadbg_start(IntPtr L, string host, int port, string xluaPathHint);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern void luadbg_poll();

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern void luadbg_detach(IntPtr L);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern IntPtr luadbg_last_error();

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern IntPtr luadbg_version();

        /// <summary>Set to false (e.g. via a menu or EditorPrefs) to disable the debugger.</summary>
        public static bool Enabled
        {
            get { return EditorPrefs.GetBool("LuaDebugBridge.Enabled", true); }
            set { EditorPrefs.SetBool("LuaDebugBridge.Enabled", value); }
        }

        private static IntPtr s_L = IntPtr.Zero;
        private static bool s_attached;
        private static bool s_unavailable;
        private static bool s_eventsHooked;
        private static string s_host = "127.0.0.1";
        private static int s_port = 9966;

        /// <summary>Attaches the debugger to the given lua_State. Safe to call when the plugin is missing.</summary>
        public static void TryAttach(IntPtr L, string host = "127.0.0.1", int port = 9966)
        {
            if (L == IntPtr.Zero || s_unavailable || !Enabled)
                return;
            s_L = L;
            s_host = host;
            s_port = port;
            HookEditorEvents();
            Attach();
        }

        /// <summary>Detaches from the current lua_State (call before disposing the LuaEnv).</summary>
        public static void Detach()
        {
            if (!s_attached)
                return;
            s_attached = false;
            try
            {
                luadbg_detach(s_L);
            }
            catch (Exception e)
            {
                Debug.LogWarning("[luadbg] detach failed: " + e.Message);
            }
        }

        private static void Attach()
        {
            if (s_attached || s_L == IntPtr.Zero)
                return;
            try
            {
                if (luadbg_start(s_L, s_host, s_port, null) == 0)
                {
                    s_attached = true;
                    Debug.Log(string.Format("[luadbg] {0} attached, connecting to IDE at {1}:{2}",
                        Marshal.PtrToStringAnsi(luadbg_version()), s_host, s_port));
                }
                else
                {
                    Debug.LogWarning("[luadbg] attach failed: " + Marshal.PtrToStringAnsi(luadbg_last_error()));
                }
            }
            catch (DllNotFoundException)
            {
                s_unavailable = true;
                Debug.LogWarning("[luadbg] luadbg native plugin not found; Lua debugging disabled.");
            }
            catch (EntryPointNotFoundException e)
            {
                s_unavailable = true;
                Debug.LogWarning("[luadbg] incompatible luadbg plugin: " + e.Message);
            }
        }

        private static void HookEditorEvents()
        {
            if (s_eventsHooked)
                return;
            s_eventsHooked = true;
            EditorApplication.update += Poll;
            EditorApplication.playModeStateChanged += OnPlayModeChanged;
            AssemblyReloadEvents.beforeAssemblyReload += Detach;
            EditorApplication.quitting += Detach;
        }

        private static void OnPlayModeChanged(PlayModeStateChange change)
        {
            switch (change)
            {
                case PlayModeStateChange.ExitingPlayMode:
                    Detach();
                    break;
                case PlayModeStateChange.EnteredPlayMode:
                    // "Enter Play Mode Options" without domain reload: the existing LuaEnv may
                    // survive across Play sessions, so re-attach the same state.
                    Attach();
                    break;
            }
        }

        private static void Poll()
        {
            if (!s_attached)
                return;
            try
            {
                luadbg_poll();
            }
            catch (Exception e)
            {
                s_unavailable = true;
                s_attached = false;
                Debug.LogWarning("[luadbg] poll failed, disabled: " + e.Message);
            }
        }
    }
}
#endif
