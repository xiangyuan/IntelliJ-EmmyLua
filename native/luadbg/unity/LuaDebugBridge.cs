#if UNITY_EDITOR
// Zero-intrusion Editor-only bridge to luadbg (EmmyLua IntelliJ debugger core, Rust).
//
// Setup (no changes to LuaModule.cs or any runtime code required):
//   1. Copy luadbg.dylib (macOS universal) / luadbg.dll (Windows x64) into Assets/Plugins/Editor/
//      and set its Plugin Importer to Editor only.
//   2. Copy this file into any Editor/ folder (e.g. Assets/Editor/LuaDebugBridge.cs).
//   3. In Rider/IDEA, start a "Lua Engine Debugger" run configuration (default 127.0.0.1:9966)
//      and press Play in Unity.
//
// Features:
//   - Automatically discovers Engine.Modules.LuaModule.ExistingInstance.XLuaEnv.L via cached
//     reflection (works regardless of asmdef layout; manual TryAttach(IntPtr L) is also kept).
//   - Registers a safe main-thread C# reflection inspector so xLua C# userdata expands in the IDE
//     (fields, safe properties, Array/IList/IDictionary, nested C# objects).
//   - Clears callbacks and detaches cleanly on Play exit, domain reload, and Editor quit.
using System;
using System.Collections;
using System.Collections.Generic;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using UnityEditor;
using UnityEngine;

namespace EmmyLua.Editor
{
    [InitializeOnLoad]
    public static class LuaDebugBridge
    {
        private const string Dll = "luadbg";
        private const string PrefEnabled = "LuaDebugBridge.Enabled";
        private const string PrefHost = "LuaDebugBridge.Host";
        private const string PrefPort = "LuaDebugBridge.Port";
        private const string MenuEnable = "Tools/Lua Debugger/Enabled";
        private const string MenuStatus = "Tools/Lua Debugger/Log Status";

        private const int MaxChildren = 200;
        private const int MaxStringLen = 512;

        // LuaValueType ordinals matching proto.kt / Lua 5.4
        private const int LuaTNil = 0;
        private const int LuaTBoolean = 1;
        private const int LuaTNumber = 3;
        private const int LuaTString = 4;
        private const int LuaTUserdata = 7;

        private const int ModeRelease = -1;
        private const int ModeSummarizeXlua = 0;
        private const int ModeExpandXlua = 1;
        private const int ModeExpandHandle = 2;

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        private delegate int CsInspectDelegate(int mode, int id, IntPtr outBuf, int outCap);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern int luadbg_start(IntPtr L, string host, int port, string xluaPathHint);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern void luadbg_poll();

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern void luadbg_detach(IntPtr L);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern void luadbg_set_cs_inspector(CsInspectDelegate cb);

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern IntPtr luadbg_last_error();

        [DllImport(Dll, CallingConvention = CallingConvention.Cdecl)]
        private static extern IntPtr luadbg_version();

        // Pinned static delegate so GC never collects the native callback thunk while registered.
        private static readonly CsInspectDelegate s_inspectDelegate = InspectCsObject;

        // Properties known to clone/leak assets or throw in Unity Editor when read via reflection.
        private static readonly HashSet<string> s_skippedUnityProperties = new HashSet<string>
        {
            "material",
            "materials",
            "mesh",
            "meshes",
        };

        private static IntPtr s_L = IntPtr.Zero;
        private static bool s_attached;
        private static bool s_unavailable;
        private static bool s_inspectorRegistered;

        // Cached reflection handles for zero-asmdef discovery of LuaModule & xLua ObjectTranslator.
        private static bool s_luaModuleSearched;
        private static PropertyInfo s_existingInstanceProp;
        private static PropertyInfo s_xluaEnvProp;
        private static PropertyInfo s_luaEnvLProp;

        private static bool s_translatorSearched;
        private static PropertyInfo s_poolInstanceProp;
        private static MethodInfo s_poolFindMethod;
        private static FieldInfo s_translatorObjectsField;
        private static MethodInfo s_objectPoolTryGetMethod;
        private static object s_cachedTranslator;
        private static IntPtr s_cachedTranslatorL = IntPtr.Zero;

        // Per-pause nested C# object handles (cleared by ModeRelease when execution resumes).
        private static readonly Dictionary<int, object> s_csHandles = new Dictionary<int, object>();
        private static int s_nextCsHandle = 1;

        public static bool Enabled
        {
            get { return EditorPrefs.GetBool(PrefEnabled, true); }
            set { EditorPrefs.SetBool(PrefEnabled, value); }
        }

        public static string Host
        {
            get { return EditorPrefs.GetString(PrefHost, "127.0.0.1"); }
            set { EditorPrefs.SetString(PrefHost, value); }
        }

        public static int Port
        {
            get { return EditorPrefs.GetInt(PrefPort, 9966); }
            set { EditorPrefs.SetInt(PrefPort, value); }
        }

        static LuaDebugBridge()
        {
            EditorApplication.update += OnEditorUpdate;
            EditorApplication.playModeStateChanged += OnPlayModeChanged;
            AssemblyReloadEvents.beforeAssemblyReload += OnBeforeUnload;
            EditorApplication.quitting += OnBeforeUnload;
        }

        [MenuItem(MenuEnable)]
        private static void ToggleEnabled()
        {
            Enabled = !Enabled;
            Menu.SetChecked(MenuEnable, Enabled);
            if (!Enabled)
            {
                Detach();
                Debug.Log("[luadbg] Lua Debugger disabled.");
            }
            else
            {
                Debug.Log("[luadbg] Lua Debugger enabled.");
                if (EditorApplication.isPlaying)
                    TryAutoAttach();
            }
        }

        [MenuItem(MenuEnable, true)]
        private static bool ValidateToggleEnabled()
        {
            Menu.SetChecked(MenuEnable, Enabled);
            return true;
        }

        [MenuItem(MenuStatus)]
        private static void LogStatus()
        {
            string ver = s_unavailable ? "unavailable" : SafeVersion();
            Debug.Log(string.Format(
                "[luadbg] enabled={0}, attached={1}, L=0x{2:X}, target={3}:{4}, version={5}, csInspector={6}",
                Enabled, s_attached, s_L.ToInt64(), Host, Port, ver, s_inspectorRegistered));
        }

        /// <summary>Manual attach entry point (optional; Editor auto-discovery handles LuaModule automatically).</summary>
        public static void TryAttach(IntPtr L, string host = null, int port = 0)
        {
            if (L == IntPtr.Zero || s_unavailable || !Enabled)
                return;
            if (!string.IsNullOrEmpty(host))
                Host = host;
            if (port > 0 && port <= 65535)
                Port = port;
            Attach(L);
        }

        /// <summary>Detaches from the current lua_State and clears the native inspector callback.</summary>
        public static void Detach()
        {
            s_csHandles.Clear();
            s_nextCsHandle = 1;
            s_cachedTranslator = null;
            s_cachedTranslatorL = IntPtr.Zero;

            if (s_inspectorRegistered)
            {
                s_inspectorRegistered = false;
                try { luadbg_set_cs_inspector(null); } catch { /* ignore */ }
            }
            if (!s_attached)
                return;
            s_attached = false;
            IntPtr oldL = s_L;
            s_L = IntPtr.Zero;
            try
            {
                if (oldL != IntPtr.Zero)
                    luadbg_detach(oldL);
            }
            catch (Exception e)
            {
                Debug.LogWarning("[luadbg] detach failed: " + e.Message);
            }
        }

        private static void OnBeforeUnload()
        {
            Detach();
        }

        private static void OnPlayModeChanged(PlayModeStateChange change)
        {
            switch (change)
            {
                case PlayModeStateChange.ExitingPlayMode:
                    Detach();
                    break;
                case PlayModeStateChange.EnteredPlayMode:
                    TryAutoAttach();
                    break;
            }
        }

        private static void OnEditorUpdate()
        {
            if (s_unavailable || !Enabled)
                return;

            if (EditorApplication.isPlaying)
                TryAutoAttach();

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

        private static void TryAutoAttach()
        {
            IntPtr L = TryGetCurrentLuaState();
            if (L != IntPtr.Zero && (!s_attached || s_L != L))
            {
                Attach(L);
            }
        }

        private static void Attach(IntPtr L)
        {
            if (L == IntPtr.Zero || s_unavailable)
                return;
            try
            {
                if (luadbg_start(L, Host, Port, null) == 0)
                {
                    s_L = L;
                    s_attached = true;
                    s_cachedTranslator = null;
                    s_cachedTranslatorL = IntPtr.Zero;
                    RegisterCsInspector();
                    Debug.Log(string.Format(
                        "[luadbg] {0} attached (L=0x{1:X}), connecting to IDE at {2}:{3}",
                        SafeVersion(), L.ToInt64(), Host, Port));
                }
                else
                {
                    Debug.LogWarning("[luadbg] attach failed: " + Marshal.PtrToStringAnsi(luadbg_last_error()));
                }
            }
            catch (DllNotFoundException)
            {
                s_unavailable = true;
                Debug.LogWarning("[luadbg] luadbg native plugin not found in Assets/Plugins/Editor/; Lua debugging disabled.");
            }
            catch (EntryPointNotFoundException e)
            {
                s_unavailable = true;
                Debug.LogWarning("[luadbg] incompatible luadbg plugin: " + e.Message);
            }
        }

        private static void RegisterCsInspector()
        {
            try
            {
                luadbg_set_cs_inspector(s_inspectDelegate);
                s_inspectorRegistered = true;
            }
            catch (EntryPointNotFoundException)
            {
                s_inspectorRegistered = false;
            }
        }

        private static string SafeVersion()
        {
            try { return Marshal.PtrToStringAnsi(luadbg_version()) ?? "unknown"; }
            catch { return "unknown"; }
        }

        // ------------------------------------------------------------ LuaModule & xLua reflection

        private static IntPtr TryGetCurrentLuaState()
        {
            if (!s_luaModuleSearched)
            {
                s_luaModuleSearched = true;
                Type moduleType = FindType("Engine.Modules.LuaModule");
                if (moduleType != null)
                {
                    s_existingInstanceProp = moduleType.GetProperty("ExistingInstance", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
                    s_xluaEnvProp = moduleType.GetProperty("XLuaEnv", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance);
                }
            }
            if (s_existingInstanceProp == null || s_xluaEnvProp == null)
                return IntPtr.Zero;

            try
            {
                object inst = s_existingInstanceProp.GetValue(null, null);
                if (inst == null)
                    return IntPtr.Zero;
                object env = s_xluaEnvProp.GetValue(inst, null);
                if (env == null)
                    return IntPtr.Zero;
                if (s_luaEnvLProp == null)
                    s_luaEnvLProp = env.GetType().GetProperty("L", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance);
                if (s_luaEnvLProp == null)
                    return IntPtr.Zero;
                object ptr = s_luaEnvLProp.GetValue(env, null);
                return ptr is IntPtr ? (IntPtr)ptr : IntPtr.Zero;
            }
            catch
            {
                return IntPtr.Zero;
            }
        }

        private static object ResolveXluaObject(int objId)
        {
            if (s_L == IntPtr.Zero || objId < 0)
                return null;

            if (!s_translatorSearched)
            {
                s_translatorSearched = true;
                Type poolType = FindType("XLua.ObjectTranslatorPool");
                if (poolType != null)
                {
                    s_poolInstanceProp = poolType.GetProperty("Instance", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
                    s_poolFindMethod = poolType.GetMethod("Find", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance, null, new[] { typeof(IntPtr) }, null);
                }
            }
            if (s_poolInstanceProp == null || s_poolFindMethod == null)
                return null;

            try
            {
                if (s_cachedTranslator == null || s_cachedTranslatorL != s_L)
                {
                    object pool = s_poolInstanceProp.GetValue(null, null);
                    if (pool == null)
                        return null;
                    s_cachedTranslator = s_poolFindMethod.Invoke(pool, new object[] { s_L });
                    s_cachedTranslatorL = s_L;
                    if (s_cachedTranslator != null && s_translatorObjectsField == null)
                    {
                        s_translatorObjectsField = s_cachedTranslator.GetType().GetField("objects", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance);
                    }
                }
                if (s_cachedTranslator == null || s_translatorObjectsField == null)
                    return null;

                object objPool = s_translatorObjectsField.GetValue(s_cachedTranslator);
                if (objPool == null)
                    return null;
                if (s_objectPoolTryGetMethod == null)
                {
                    s_objectPoolTryGetMethod = objPool.GetType().GetMethod("TryGetValue", BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance);
                }
                if (s_objectPoolTryGetMethod == null)
                    return null;

                object[] args = { objId, null };
                object ok = s_objectPoolTryGetMethod.Invoke(objPool, args);
                return ok is bool && (bool)ok ? args[1] : null;
            }
            catch
            {
                return null;
            }
        }

        private static Type FindType(string fullName)
        {
            foreach (Assembly asm in AppDomain.CurrentDomain.GetAssemblies())
            {
                try
                {
                    Type t = asm.GetType(fullName, false);
                    if (t != null)
                        return t;
                }
                catch { /* ignore dynamic/unloaded assemblies */ }
            }
            return null;
        }

        // ------------------------------------------------------------ C# userdata reflection inspector

        private static int InspectCsObject(int mode, int id, IntPtr outBuf, int outCap)
        {
            try
            {
                if (mode == ModeRelease)
                {
                    s_csHandles.Clear();
                    s_nextCsHandle = 1;
                    return 0;
                }

                object obj = null;
                if (mode == ModeSummarizeXlua || mode == ModeExpandXlua)
                    obj = ResolveXluaObject(id);
                else if (mode == ModeExpandHandle)
                    s_csHandles.TryGetValue(id, out obj);

                if (obj == null)
                    return -1;

                bool expand = (mode == ModeExpandXlua || mode == ModeExpandHandle);
                string json = BuildInspectJson(obj, expand);
                byte[] bytes = Encoding.UTF8.GetBytes(json);
                if (outBuf != IntPtr.Zero && outCap >= bytes.Length)
                    Marshal.Copy(bytes, 0, outBuf, bytes.Length);
                return bytes.Length;
            }
            catch
            {
                return -1;
            }
        }

        private static bool IsDestroyedUnityObject(object obj)
        {
            UnityEngine.Object uo = obj as UnityEngine.Object;
            return !ReferenceEquals(uo, null) && uo == null;
        }

        private static string SafeSummary(object obj)
        {
            if (obj == null)
                return "null";
            if (IsDestroyedUnityObject(obj))
                return "null (destroyed " + obj.GetType().Name + ")";
            try
            {
                string s = obj.ToString();
                if (string.IsNullOrEmpty(s))
                    s = obj.GetType().FullName ?? obj.GetType().Name;
                if (s.Length > MaxStringLen)
                    s = s.Substring(0, MaxStringLen) + "...";
                return s;
            }
            catch
            {
                return obj.GetType().FullName ?? obj.GetType().Name;
            }
        }

        private static int AllocCsHandle(object obj)
        {
            int handle = s_nextCsHandle++;
            s_csHandles[handle] = obj;
            return handle;
        }

        private static bool IsPrimitiveDisplay(object v)
        {
            if (v == null || IsDestroyedUnityObject(v))
                return true;
            Type t = v.GetType();
            return t.IsPrimitive || t.IsEnum || v is string || v is decimal;
        }

        private static string BuildInspectJson(object obj, bool expand)
        {
            Type type = obj.GetType();
            StringBuilder sb = new StringBuilder(expand ? 1024 : 128);
            sb.Append("{\"typeName\":");
            AppendJsonString(sb, type.FullName ?? type.Name);
            sb.Append(",\"summary\":");
            AppendJsonString(sb, SafeSummary(obj));

            if (expand && !IsDestroyedUnityObject(obj))
            {
                sb.Append(",\"children\":[");
                int count = 0;
                int skipped = 0;

                // 1. Collection items (Array / IList / IDictionary)
                IDictionary dict = obj as IDictionary;
                if (dict != null)
                {
                    foreach (DictionaryEntry entry in dict)
                    {
                        if (count < MaxChildren)
                        {
                            string keyName = SafeSummary(entry.Key);
                            AppendMember(sb, ref count, keyName, LuaTString, entry.Value);
                        }
                        else
                        {
                            skipped++;
                        }
                    }
                }
                else
                {
                    IList list = obj as IList;
                    if (list != null)
                    {
                        int n = list.Count;
                        for (int i = 0; i < n; i++)
                        {
                            if (count < MaxChildren)
                            {
                                object elem = null;
                                try { elem = list[i]; } catch { /* ignore */ }
                                AppendMember(sb, ref count, i.ToString(), LuaTNumber, elem);
                            }
                            else
                            {
                                skipped++;
                            }
                        }
                    }
                }

                // 2. Instance fields (public + non-public)
                HashSet<string> seen = new HashSet<string>();
                FieldInfo[] fields = type.GetFields(BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance);
                for (int i = 0; i < fields.Length; i++)
                {
                    FieldInfo f = fields[i];
                    if (f.Name.StartsWith("<") && f.Name.EndsWith("k__BackingField"))
                        continue; // covered by property
                    if (!seen.Add(f.Name))
                        continue;
                    if (count >= MaxChildren)
                    {
                        skipped++;
                        continue;
                    }
                    try
                    {
                        AppendMember(sb, ref count, f.Name, LuaTString, f.GetValue(obj));
                    }
                    catch (Exception e)
                    {
                        AppendErrorMember(sb, ref count, f.Name, e);
                    }
                }

                // 3. Safe public instance properties
                bool isUnityType = typeof(UnityEngine.Object).IsAssignableFrom(type);
                PropertyInfo[] props = type.GetProperties(BindingFlags.Public | BindingFlags.Instance);
                for (int i = 0; i < props.Length; i++)
                {
                    PropertyInfo p = props[i];
                    if (!p.CanRead || p.GetIndexParameters().Length > 0)
                        continue;
                    if (isUnityType && s_skippedUnityProperties.Contains(p.Name))
                        continue;
                    if (IsObsoleteError(p))
                        continue;
                    if (!seen.Add(p.Name))
                        continue;
                    if (count >= MaxChildren)
                    {
                        skipped++;
                        continue;
                    }
                    try
                    {
                        AppendMember(sb, ref count, p.Name, LuaTString, p.GetValue(obj, null));
                    }
                    catch (Exception e)
                    {
                        AppendErrorMember(sb, ref count, p.Name, e);
                    }
                }

                if (skipped > 0)
                {
                    AppendRawMember(sb, ref count, "(more)", LuaTString, skipped + " more members not shown", LuaTNil, "", 0);
                }
                sb.Append(']');
            }

            sb.Append('}');
            return sb.ToString();
        }

        private static bool IsObsoleteError(MemberInfo m)
        {
            try
            {
                object[] attrs = m.GetCustomAttributes(typeof(ObsoleteAttribute), true);
                for (int i = 0; i < attrs.Length; i++)
                {
                    ObsoleteAttribute obs = attrs[i] as ObsoleteAttribute;
                    if (obs != null && obs.IsError)
                        return true;
                }
            }
            catch { /* ignore */ }
            return false;
        }

        private static void AppendMember(StringBuilder sb, ref int count, string name, int nameType, object val)
        {
            if (val == null)
            {
                AppendRawMember(sb, ref count, name, nameType, "null", LuaTNil, "null", 0);
                return;
            }
            if (IsDestroyedUnityObject(val))
            {
                AppendRawMember(sb, ref count, name, nameType, "null (destroyed)", LuaTNil, val.GetType().Name, 0);
                return;
            }
            if (val is bool)
            {
                AppendRawMember(sb, ref count, name, nameType, ((bool)val) ? "true" : "false", LuaTBoolean, "bool", 0);
                return;
            }
            if (val is string)
            {
                string s = (string)val;
                if (s.Length > MaxStringLen)
                    s = s.Substring(0, MaxStringLen) + "...";
                AppendRawMember(sb, ref count, name, nameType, s, LuaTString, "string", 0);
                return;
            }
            Type t = val.GetType();
            if (val is sbyte || val is byte || val is short || val is ushort ||
                val is int || val is uint || val is long || val is ulong ||
                val is float || val is double || val is decimal)
            {
                AppendRawMember(sb, ref count, name, nameType, Convert.ToString(val, System.Globalization.CultureInfo.InvariantCulture), LuaTNumber, t.Name, 0);
                return;
            }
            if (t.IsEnum || val is char)
            {
                AppendRawMember(sb, ref count, name, nameType, val.ToString(), LuaTString, t.Name, 0);
                return;
            }
            // Expandable C# struct / reference object
            int handle = IsPrimitiveDisplay(val) ? 0 : AllocCsHandle(val);
            AppendRawMember(sb, ref count, name, nameType, SafeSummary(val), LuaTUserdata, "C#", handle);
        }

        private static void AppendErrorMember(StringBuilder sb, ref int count, string name, Exception e)
        {
            Exception inner = e is TargetInvocationException && e.InnerException != null ? e.InnerException : e;
            AppendRawMember(sb, ref count, name, LuaTString, "<error: " + inner.GetType().Name + ">", LuaTNil, "", 0);
        }

        private static void AppendRawMember(
            StringBuilder sb,
            ref int count,
            string name,
            int nameType,
            string value,
            int valueType,
            string valueTypeName,
            int csHandle)
        {
            if (count > 0)
                sb.Append(',');
            count++;
            sb.Append("{\"name\":");
            AppendJsonString(sb, name);
            sb.Append(",\"nameType\":");
            sb.Append(nameType);
            sb.Append(",\"value\":");
            AppendJsonString(sb, value);
            sb.Append(",\"valueType\":");
            sb.Append(valueType);
            sb.Append(",\"valueTypeName\":");
            AppendJsonString(sb, valueTypeName);
            sb.Append(",\"csHandle\":");
            sb.Append(csHandle);
            sb.Append('}');
        }

        private static void AppendJsonString(StringBuilder sb, string s)
        {
            sb.Append('"');
            if (s != null)
            {
                for (int i = 0; i < s.Length; i++)
                {
                    char c = s[i];
                    switch (c)
                    {
                        case '"': sb.Append("\\\""); break;
                        case '\\': sb.Append("\\\\"); break;
                        case '\b': sb.Append("\\b"); break;
                        case '\f': sb.Append("\\f"); break;
                        case '\n': sb.Append("\\n"); break;
                        case '\r': sb.Append("\\r"); break;
                        case '\t': sb.Append("\\t"); break;
                        default:
                            if (c < 0x20)
                                sb.AppendFormat("\\u{0:X4}", (int)c);
                            else
                                sb.Append(c);
                            break;
                    }
                }
            }
            sb.Append('"');
        }
    }
}
#endif
