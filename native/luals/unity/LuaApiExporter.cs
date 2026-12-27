#if UNITY_EDITOR
// Zero-intrusion Editor-only xLua C# API reflection exporter for EmmyLua Rust Language Server.
//
// Setup (no changes to runtime code required):
//   1. Place this file in Assets/Editor/EmmyLua/LuaApiExporter.cs (or click
//      Tools -> EmmyLua -> Install Unity Editor xLua API Exporter in Rider/IDEA).
//   2. In Unity Editor, run Tools -> EmmyLua -> Export xLua C# API.
//   3. Reflected CS.* LuaCATS/EmmyLua stubs are written into <ProjectRoot>/.emmy/unity-api/
//      and automatically picked up by IntelliJ-EmmyLua's Rust LSP engine.
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text;
using UnityEditor;
using UnityEngine;

namespace EmmyLua.Editor
{
    [InitializeOnLoad]
    public static class LuaApiExporter
    {
        private const string PrefAutoExport = "EmmyLua.ApiExporter.AutoOnReload";
        private const string MenuExportNow = "Tools/EmmyLua/Export xLua C# API";
        private const string MenuAutoExport = "Tools/EmmyLua/Auto Export API on Reload";

        private static readonly HashSet<string> LuaKeywords = new HashSet<string>
        {
            "and", "break", "do", "else", "elseif", "end", "false", "for", "function",
            "goto", "if", "in", "local", "nil", "not", "or", "repeat", "return",
            "then", "true", "until", "while"
        };

        private static readonly HashSet<string> CoreUnityAssemblies = new HashSet<string>
        {
            "UnityEngine.CoreModule",
            "UnityEngine.UI",
            "UnityEngine.UIModule",
            "UnityEngine.PhysicsModule",
            "UnityEngine.Physics2DModule",
            "UnityEngine.AnimationModule",
            "UnityEngine.AudioModule",
            "UnityEngine.InputLegacyModule",
            "UnityEngine.ParticleSystemModule",
            "UnityEngine.AssetBundleModule",
            "UnityEngine.UnityWebRequestModule",
            "UnityEngine.TextRenderingModule",
            "UnityEngine.ImageConversionModule",
            "Unity.TextMeshPro"
        };

        static LuaApiExporter()
        {
            if (EditorPrefs.GetBool(PrefAutoExport, false))
            {
                EditorApplication.delayCall += () =>
                {
                    try
                    {
                        ExportAll(silent: true);
                    }
                    catch (Exception ex)
                    {
                        Debug.LogWarning("[EmmyLua] Auto API export failed: " + ex.Message);
                    }
                };
            }
        }

        [MenuItem(MenuExportNow, false, 100)]
        public static void MenuExport()
        {
            ExportAll(silent: false);
        }

        [MenuItem(MenuAutoExport, false, 101)]
        public static void ToggleAutoExport()
        {
            var next = !EditorPrefs.GetBool(PrefAutoExport, false);
            EditorPrefs.SetBool(PrefAutoExport, next);
            Menu.SetChecked(MenuAutoExport, next);
        }

        [MenuItem(MenuAutoExport, true)]
        public static bool ToggleAutoExportValidate()
        {
            Menu.SetChecked(MenuAutoExport, EditorPrefs.GetBool(PrefAutoExport, false));
            return true;
        }

        public static void ExportAll(bool silent)
        {
            var projectRoot = Path.GetFullPath(Path.Combine(Application.dataPath, ".."));
            var outDir = Path.Combine(projectRoot, ".emmy", "unity-api");
            Directory.CreateDirectory(outDir);

            var exportedTypes = CollectTargetTypes();
            var grouped = new SortedDictionary<string, List<Type>>(StringComparer.Ordinal);
            var namespaces = new SortedSet<string>(StringComparer.Ordinal);

            foreach (var type in exportedTypes)
            {
                var fullName = FormatCsFullName(type);
                if (string.IsNullOrEmpty(fullName)) continue;

                CollectNamespaces(fullName, namespaces);
                var groupName = PickOutputGroup(type);
                if (!grouped.TryGetValue(groupName, out var list))
                {
                    list = new List<Type>();
                    grouped[groupName] = list;
                }
                list.Add(type);
            }

            WriteRootFile(Path.Combine(outDir, "CS_Root.d.lua"), namespaces);

            foreach (var kv in grouped)
            {
                var filePath = Path.Combine(outDir, kv.Key + ".d.lua");
                kv.Value.Sort((a, b) => string.CompareOrdinal(FormatCsFullName(a), FormatCsFullName(b)));
                WriteGroupFile(filePath, kv.Key, kv.Value);
            }

            if (!silent)
            {
                Debug.Log($"[EmmyLua] Exported {exportedTypes.Count} xLua C# types across {grouped.Count} file(s) to {outDir}");
            }
        }

        private static List<Type> CollectTargetTypes()
        {
            var result = new HashSet<Type>();
            var assemblies = AppDomain.CurrentDomain.GetAssemblies();

            // 1. Collect explicit xLua [LuaCallCSharp] lists from static configuration properties/fields
            foreach (var asm in assemblies)
            {
                foreach (var type in SafeGetTypes(asm))
                {
                    if (!IsExportableType(type)) continue;

                    if (HasAttributeNamed(type, "LuaCallCSharpAttribute"))
                    {
                        result.Add(type);
                    }

                    // Discover static `List<Type> LuaCallCSharp` members inside GenConfig classes
                    const BindingFlags flags = BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static;
                    foreach (var prop in type.GetProperties(flags))
                    {
                        if (HasAttributeNamed(prop, "LuaCallCSharpAttribute"))
                        {
                            TryAddTypeEnumerable(prop.GetValue(null), result);
                        }
                    }
                    foreach (var field in type.GetFields(flags))
                    {
                        if (HasAttributeNamed(field, "LuaCallCSharpAttribute"))
                        {
                            TryAddTypeEnumerable(field.GetValue(null), result);
                        }
                    }
                }
            }

            // 2. Collect curated UnityEngine / UI / TMPro & user Assembly-CSharp public runtime types
            foreach (var asm in assemblies)
            {
                var asmName = asm.GetName().Name ?? "";
                bool isCoreUnity = CoreUnityAssemblies.Contains(asmName);
                bool isUserRuntime = asmName == "Assembly-CSharp"
                    || (!asmName.StartsWith("Unity", StringComparison.Ordinal)
                        && !asmName.StartsWith("System", StringComparison.Ordinal)
                        && !asmName.StartsWith("Microsoft", StringComparison.Ordinal)
                        && !asmName.StartsWith("mscorlib", StringComparison.Ordinal)
                        && !asmName.StartsWith("Mono.", StringComparison.Ordinal)
                        && !asmName.Contains("Editor")
                        && !asmName.Contains("Test"));

                if (!isCoreUnity && !isUserRuntime) continue;

                foreach (var type in SafeGetTypes(asm))
                {
                    if (!IsExportableType(type)) continue;
                    if (isCoreUnity && !IsUsefulUnityRuntimeType(type)) continue;
                    result.Add(type);
                }
            }

            return result.ToList();
        }

        private static bool IsExportableType(Type t)
        {
            if (t == null || !t.IsPublic && !t.IsNestedPublic) return false;
            if (t.IsGenericTypeDefinition || t.ContainsGenericParameters) return false;
            if (t.IsSpecialName) return false;
            if (t.Name.StartsWith("<", StringComparison.Ordinal)) return false;
            if (typeof(Delegate).IsAssignableFrom(t)) return false;
            if (typeof(Attribute).IsAssignableFrom(t)) return false;
            if (HasAttributeNamed(t, "ObsoleteAttribute") && HasAttributeNamed(t, "BlackListAttribute")) return false;
            if (t.Namespace != null && t.Namespace.StartsWith("UnityEditor", StringComparison.Ordinal)) return false;
            return true;
        }

        private static bool IsUsefulUnityRuntimeType(Type t)
        {
            var ns = t.Namespace ?? "";
            if (ns == "UnityEngine" || ns == "UnityEngine.UI" || ns == "UnityEngine.Events"
                || ns == "UnityEngine.SceneManagement" || ns == "UnityEngine.Networking"
                || ns == "TMPro")
            {
                return !t.Name.StartsWith("Internal", StringComparison.Ordinal);
            }
            return false;
        }

        private static void WriteRootFile(string path, SortedSet<string> namespaces)
        {
            var sb = new StringBuilder(4096);
            sb.AppendLine("---@meta");
            sb.AppendLine("-- Auto-generated by EmmyLua Unity xLua API Exporter.");
            sb.AppendLine();
            sb.AppendLine("---@class CS");
            sb.AppendLine("CS = {}");
            sb.AppendLine();
            sb.AppendLine("---@param csType any");
            sb.AppendLine("---@return CS.System.Type");
            sb.AppendLine("function typeof(csType) end");
            sb.AppendLine();
            sb.AppendLine("---@class CS.System.Type");
            sb.AppendLine("---@field Name string");
            sb.AppendLine("---@field FullName string");
            sb.AppendLine();

            foreach (var ns in namespaces)
            {
                sb.Append(ns).AppendLine(" = {}");
            }

            WriteIfChanged(path, sb.ToString());
        }

        private static void WriteGroupFile(string path, string groupName, List<Type> types)
        {
            var sb = new StringBuilder(32768);
            sb.AppendLine("---@meta");
            sb.AppendLine("-- Auto-generated by EmmyLua Unity xLua API Exporter (" + groupName + ").");
            sb.AppendLine();

            foreach (var type in types)
            {
                EmitType(sb, type);
            }

            WriteIfChanged(path, sb.ToString());
        }

        private static void EmitType(StringBuilder sb, Type type)
        {
            var csName = "CS." + FormatCsFullName(type);
            var baseType = type.BaseType;
            if (baseType != null && baseType != typeof(object) && baseType != typeof(ValueType)
                && baseType != typeof(Enum) && IsExportableType(baseType))
            {
                sb.Append("---@class ").Append(csName).Append(" : CS.").AppendLine(FormatCsFullName(baseType));
            }
            else
            {
                sb.Append("---@class ").AppendLine(csName);
            }

            if (type.IsEnum)
            {
                foreach (var name in Enum.GetNames(type))
                {
                    if (IsValidIdent(name))
                    {
                        sb.Append("---@field ").Append(name).Append(' ').AppendLine(csName);
                    }
                }
                sb.Append(csName).AppendLine(" = {}");
                sb.AppendLine();
                return;
            }

            var emittedFields = new HashSet<string>(StringComparer.Ordinal);
            const BindingFlags memberFlags = BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly;

            foreach (var field in type.GetFields(memberFlags))
            {
                if (field.IsSpecialName || !IsValidIdent(field.Name)) continue;
                if (!emittedFields.Add(field.Name)) continue;
                sb.Append("---@field ").Append(field.Name).Append(' ').AppendLine(MapTypeToLua(field.FieldType));
            }

            foreach (var prop in type.GetProperties(memberFlags))
            {
                if (prop.IsSpecialName || prop.GetIndexParameters().Length > 0 || !IsValidIdent(prop.Name)) continue;
                if (!emittedFields.Add(prop.Name)) continue;
                sb.Append("---@field ").Append(prop.Name).Append(' ').AppendLine(MapTypeToLua(prop.PropertyType));
            }

            // Constructors as `@overload fun(...): CS.Type`
            foreach (var ctor in type.GetConstructors(BindingFlags.Public | BindingFlags.Instance))
            {
                var parms = ctor.GetParameters();
                sb.Append("---@overload fun(");
                for (int i = 0; i < parms.Length; i++)
                {
                    if (i > 0) sb.Append(", ");
                    sb.Append(SanitizeParam(parms[i].Name, i));
                    if (parms[i].IsOptional) sb.Append('?');
                    sb.Append(": ").Append(MapTypeToLua(parms[i].ParameterType));
                }
                sb.Append("): ").AppendLine(csName);
            }

            sb.Append(csName).AppendLine(" = {}");

            // Group overloaded methods by (isStatic, name)
            var methods = type.GetMethods(memberFlags)
                .Where(m => !m.IsSpecialName && !m.IsGenericMethodDefinition && IsValidIdent(m.Name))
                .GroupBy(m => (m.IsStatic, m.Name));

            foreach (var group in methods)
            {
                var overloads = group.ToList();
                var primary = overloads[0];
                for (int i = 1; i < overloads.Count; i++)
                {
                    EmitMethodOverload(sb, overloads[i]);
                }

                var parms = primary.GetParameters();
                for (int i = 0; i < parms.Length; i++)
                {
                    var p = parms[i];
                    sb.Append("---@param ").Append(SanitizeParam(p.Name, i));
                    if (p.IsOptional) sb.Append('?');
                    sb.Append(' ').AppendLine(MapTypeToLua(p.ParameterType));
                }
                if (primary.ReturnType != typeof(void))
                {
                    sb.Append("---@return ").AppendLine(MapTypeToLua(primary.ReturnType));
                }

                sb.Append("function ").Append(csName).Append(group.Key.IsStatic ? '.' : ':').Append(group.Key.Name).Append('(');
                for (int i = 0; i < parms.Length; i++)
                {
                    if (i > 0) sb.Append(", ");
                    sb.Append(SanitizeParam(parms[i].Name, i));
                }
                sb.AppendLine(") end");
            }

            sb.AppendLine();
        }

        private static void EmitMethodOverload(StringBuilder sb, MethodInfo m)
        {
            var parms = m.GetParameters();
            sb.Append("---@overload fun(");
            int idx = 0;
            if (!m.IsStatic)
            {
                sb.Append("self: any");
                idx++;
            }
            for (int i = 0; i < parms.Length; i++)
            {
                if (idx > 0) sb.Append(", ");
                sb.Append(SanitizeParam(parms[i].Name, i));
                if (parms[i].IsOptional) sb.Append('?');
                sb.Append(": ").Append(MapTypeToLua(parms[i].ParameterType));
                idx++;
            }
            sb.Append(')');
            if (m.ReturnType != typeof(void))
            {
                sb.Append(": ").Append(MapTypeToLua(m.ReturnType));
            }
            sb.AppendLine();
        }

        private static string MapTypeToLua(Type t)
        {
            if (t == null) return "any";
            if (t.IsByRef) t = t.GetElementType() ?? typeof(object);
            var nullable = Nullable.GetUnderlyingType(t);
            if (nullable != null) return MapTypeToLua(nullable) + "?";

            if (t == typeof(void)) return "nil";
            if (t == typeof(bool)) return "boolean";
            if (t == typeof(string) || t == typeof(char)) return "string";
            if (t == typeof(int) || t == typeof(uint) || t == typeof(long) || t == typeof(ulong)
                || t == typeof(short) || t == typeof(ushort) || t == typeof(byte) || t == typeof(sbyte))
            {
                return "integer";
            }
            if (t == typeof(float) || t == typeof(double) || t == typeof(decimal)) return "number";
            if (t == typeof(object)) return "any";
            if (typeof(Delegate).IsAssignableFrom(t)) return "function";

            if (t.IsArray)
            {
                return MapTypeToLua(t.GetElementType()) + "[]";
            }

            if (t.IsGenericType)
            {
                var def = t.GetGenericTypeDefinition();
                var args = t.GetGenericArguments();
                if ((def == typeof(List<>) || def == typeof(IList<>) || def == typeof(IEnumerable<>)) && args.Length == 1)
                {
                    return MapTypeToLua(args[0]) + "[]";
                }
                if ((def == typeof(Dictionary<,>) || def == typeof(IDictionary<,>)) && args.Length == 2)
                {
                    return $"table<{MapTypeToLua(args[0])}, {MapTypeToLua(args[1])}>";
                }
                return "any";
            }

            var fullName = FormatCsFullName(t);
            return string.IsNullOrEmpty(fullName) ? "any" : "CS." + fullName;
        }

        private static string FormatCsFullName(Type t)
        {
            var raw = t.FullName;
            if (string.IsNullOrEmpty(raw)) return "";
            if (raw.Contains('`') || raw.Contains('[')) return "";
            return raw.Replace('+', '.');
        }

        private static void CollectNamespaces(string fullName, SortedSet<string> namespaces)
        {
            var parts = fullName.Split('.');
            if (parts.Length <= 1) return;
            var acc = "CS";
            for (int i = 0; i < parts.Length - 1; i++)
            {
                acc += "." + parts[i];
                namespaces.Add(acc);
            }
        }

        private static string PickOutputGroup(Type type)
        {
            var ns = type.Namespace ?? "";
            if (ns.StartsWith("UnityEngine.UI", StringComparison.Ordinal)) return "UnityEngine_UI";
            if (ns.StartsWith("UnityEngine", StringComparison.Ordinal)) return "UnityEngine";
            if (ns.StartsWith("TMPro", StringComparison.Ordinal)) return "TMPro";
            return "GameProject";
        }

        private static string SanitizeParam(string name, int index)
        {
            if (string.IsNullOrEmpty(name) || !IsValidIdent(name)) return "arg" + index;
            return LuaKeywords.Contains(name) ? name + "_" : name;
        }

        private static bool IsValidIdent(string s)
        {
            if (string.IsNullOrEmpty(s)) return false;
            if (!(char.IsLetter(s[0]) || s[0] == '_')) return false;
            for (int i = 1; i < s.Length; i++)
            {
                if (!(char.IsLetterOrDigit(s[i]) || s[i] == '_')) return false;
            }
            return true;
        }

        private static bool HasAttributeNamed(MemberInfo member, string attrName)
        {
            try
            {
                foreach (var attr in member.GetCustomAttributes(false))
                {
                    if (attr.GetType().Name == attrName) return true;
                }
            }
            catch
            {
                // Ignore custom attributes from unloaded assemblies
            }
            return false;
        }

        private static void TryAddTypeEnumerable(object value, HashSet<Type> target)
        {
            if (value is IEnumerable<Type> list)
            {
                foreach (var t in list)
                {
                    if (IsExportableType(t)) target.Add(t);
                }
            }
        }

        private static Type[] SafeGetTypes(Assembly asm)
        {
            try
            {
                return asm.GetTypes();
            }
            catch (ReflectionTypeLoadException ex)
            {
                return ex.Types.Where(t => t != null).ToArray();
            }
            catch
            {
                return Array.Empty<Type>();
            }
        }

        private static void WriteIfChanged(string path, string content)
        {
            if (File.Exists(path) && File.ReadAllText(path, Encoding.UTF8) == content)
            {
                return;
            }
            File.WriteAllText(path, content, new UTF8Encoding(false));
        }
    }
}
#endif
