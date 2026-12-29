package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.navigation.actions.TypeDeclarationPlaceAwareProvider
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiWhiteSpace
import com.intellij.psi.util.PsiTreeUtil
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.psi.*

/**
 * Cross-language Go To Type Declaration (`Ctrl+Shift+B` / `Cmd+Shift+B` / `Cmd+Shift+Click`).
 *
 * `emmylua_ls 0.25.1` does not implement `textDocument/typeDefinition`, so this provider uses
 * `TypeDeclarationPlaceAwareProvider` at the live caret offset to query `textDocument/hover`,
 * extract the inferred Lua / C# / Protobuf / Prefab component type(s), and resolve them straight
 * into the real `.cs`, `.lua`, `.proto`, or `.d.lua` API declaration via `LuaSourceIndexService`
 * and LSP `workspace/symbol` fallback!
 */
class LuaLspTypeDeclarationProvider : TypeDeclarationPlaceAwareProvider {

    override fun getSymbolTypeDeclarations(
        symbol: PsiElement,
        editor: Editor?,
        offset: Int
    ): Array<PsiElement>? {
        if (!symbol.isValid || symbol is PsiWhiteSpace) return null
        val project = symbol.project
        if (!LuaAnalysisEngineMode.isLspActive(project)) return null

        val targetFile: VirtualFile
        val line: Int
        val col: Int

        if (editor != null) {
            val doc = editor.document
            val vf = FileDocumentManager.getInstance().getFile(doc)
                ?: symbol.containingFile?.virtualFile
                ?: return null
            if (!LuaAnalysisEngineMode.isLuaVirtualFile(vf)) return null
            val clamped = offset.coerceIn(0, doc.textLength)
            targetFile = vf
            line = doc.getLineNumber(clamped)
            col = clamped - doc.getLineStartOffset(line)
        } else {
            val vf = symbol.containingFile?.virtualFile ?: return null
            if (!LuaAnalysisEngineMode.isLuaVirtualFile(vf)) return null
            val doc = FileDocumentManager.getInstance().getDocument(vf) ?: return null
            val anchor = (symbol as? com.intellij.psi.PsiNameIdentifierOwner)?.nameIdentifier ?: symbol
            val clamped = anchor.textRange?.startOffset?.coerceIn(0, doc.textLength) ?: return null
            targetFile = vf
            line = doc.getLineNumber(clamped)
            col = clamped - doc.getLineStartOffset(line)
        }

        val hoverText = LuaLspLifecycleBridge.instance.resolveHoverViaLsp(project, targetFile, line, col)
            ?: return null
        val typeNames = extractCandidateTypeNames(hoverText)
        if (typeNames.isEmpty()) return null

        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val resolved = LinkedHashSet<PsiElement>()

        for (rawType in typeNames) {
            val found = resolveTypeNameToDeclarations(project, sourceIndex, rawType)
            for (elem in found) {
                resolved.add(elem)
            }
            if (resolved.size >= 8) break
        }

        return resolved.takeIf { it.isNotEmpty() }?.toTypedArray()
    }

    override fun getSymbolTypeDeclarations(symbol: PsiElement): Array<PsiElement>? {
        return getSymbolTypeDeclarations(symbol, null, symbol.textOffset)
    }

    private fun resolveTypeNameToDeclarations(
        project: Project,
        sourceIndex: LuaSourceIndexService,
        rawType: String
    ): List<PsiElement> {
        val candidates = linkedSetOf(rawType)
        if (rawType.startsWith("CS.")) {
            candidates.add(rawType.removePrefix("CS."))
        } else if (rawType.contains('.') || rawType.firstOrNull()?.isUpperCase() == true) {
            candidates.add("CS.$rawType")
        }

        // 1. Direct lookup in `source_index.json` -> jumps straight to `.cs`, `.lua`, `.proto`, `.prefab`!
        for (key in candidates) {
            val loc = sourceIndex.resolveSymbol(key)
            if (loc != null) {
                sourceIndex.resolveToPsiElement(loc)?.let { elem ->
                    return listOf(liftToDeclaration(elem))
                }
            }
        }

        // 2. Fallback to LSP `workspace/symbol` (handles DLL-only Unity types like
        //    `CS.UnityEngine.UI.Slider` or local `---@class` definitions in `.d.lua` / libraries)
        val lspBridge = LuaLspLifecycleBridge.instance
        for (key in candidates) {
            val targets = lspBridge.resolveWorkspaceSymbolViaLsp(project, key)
            if (targets.isNotEmpty()) {
                val out = mutableListOf<PsiElement>()
                for (target in targets) {
                    if (sourceIndex.isGeneratedStubFile(target.file)) {
                        val realLoc = sourceIndex.extractEmmySourceMarker(target.file, target.zeroBasedLine)
                        val realElem = realLoc?.let { sourceIndex.resolveToPsiElement(it) }
                        if (realElem != null) {
                            out.add(liftToDeclaration(realElem))
                            continue
                        }
                    }
                    sourceIndex.resolveVirtualFilePosition(
                        target.file,
                        target.zeroBasedLine,
                        target.zeroBasedCharacter
                    )?.let { out.add(liftToDeclaration(it)) }
                }
                if (out.isNotEmpty()) return out
            }
        }
        return emptyList()
    }

    private fun liftToDeclaration(leaf: PsiElement): PsiElement {
        val decl = PsiTreeUtil.getParentOfType(
            leaf,
            LuaDocTagClass::class.java,
            LuaClassMethodDef::class.java,
            LuaFuncDef::class.java,
            LuaLocalFuncDef::class.java,
            LuaNameDef::class.java
        )
        if (decl != null) {
            val vf = leaf.containingFile?.virtualFile
            val doc = vf?.let { FileDocumentManager.getInstance().getDocument(it) }
            if (doc != null) {
                val leafLine = doc.getLineNumber(leaf.textOffset.coerceIn(0, doc.textLength))
                val declLine = doc.getLineNumber(decl.textOffset.coerceIn(0, doc.textLength))
                if (leafLine == declLine) return decl
            }
        }
        return leaf
    }

    companion object {
        private val PRIMITIVE_TYPES = setOf(
            "nil", "boolean", "bool", "number", "integer", "int", "float", "double",
            "string", "table", "function", "fun", "thread", "userdata", "lightuserdata",
            "any", "unknown", "void", "never", "true", "false", "self", "local", "global",
            "field", "parameter", "method", "class", "alias", "enum", "async", "overload"
        )

        private val TYPE_TOKEN_REGEX = Regex("""[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*""")

        /**
         * Parses inferred type name(s) from `emmylua_ls` hover markdown, e.g.:
         * - ```lua\n(field) GameStartInit.Slider: CS.UnityEngine.UI.Slider\n``` -> ["CS.UnityEngine.UI.Slider"]
         * - ```lua\nlocal bag: BagManager\n``` -> ["BagManager"]
         * - ```lua\n(method) UIMgr:Get(name: string) -> MainPanel?\n``` -> ["MainPanel"]
         * - ```lua\n(field) GameStartInit.TxtState: CustomText\n``` -> ["CustomText"]
         */
        fun extractCandidateTypeNames(hoverMarkdown: String): List<String> {
            val codeBlock = extractFirstLuaCodeBlock(hoverMarkdown)
            val lines = codeBlock.lines()
                .map { it.trim() }
                .filter { it.isNotEmpty() && !it.startsWith("--") }
            if (lines.isEmpty()) return emptyList()

            val out = LinkedHashSet<String>()
            for (line in lines.take(4)) {
                val typePart = extractTypeExpressionFromLine(line) ?: continue
                // Split union / multi-return / generic argument lists while preserving qualified names
                val cleaned = typePart
                    .replace("fun(", " ")
                    .replace("?", " ")
                    .replace("[]", " ")
                for (match in TYPE_TOKEN_REGEX.findAll(cleaned)) {
                    val tok = match.value
                    val lower = tok.lowercase()
                    if (lower in PRIMITIVE_TYPES) continue
                    // Skip parameter names inside `fun(self: Foo, x: number): Bar` by preferring
                    // types that either contain `.` or start with uppercase (or are the sole token)
                    if (tok.contains('.') || tok.first().isUpperCase() || out.isEmpty()) {
                        out.add(tok)
                    }
                }
            }
            return out.toList()
        }

        private fun extractFirstLuaCodeBlock(markdown: String): String {
            val startIdx = markdown.indexOf("```")
            if (startIdx < 0) return markdown
            val afterFence = markdown.indexOf('\n', startIdx + 3)
            if (afterFence < 0) return markdown
            val endIdx = markdown.indexOf("```", afterFence + 1)
            return if (endIdx > afterFence) {
                markdown.substring(afterFence + 1, endIdx)
            } else {
                markdown.substring(afterFence + 1)
            }
        }

        private fun extractTypeExpressionFromLine(line: String): String? {
            // 1. Function return type (`-> ReturnType`)
            val arrowIdx = line.lastIndexOf("->")
            if (arrowIdx >= 0) {
                return line.substring(arrowIdx + 2).trim()
            }
            // 2. Strip trailing `= <literal>` default/value preview (`local x: Foo = ...`)
            val beforeEq = stripTopLevelEquals(line)
            // 3. Find the type separator `:` outside parentheses/brackets (so `Foo:Bar()` isn't split mid-name)
            val colonIdx = findTypeColonIndex(beforeEq)
            if (colonIdx >= 0) {
                return beforeEq.substring(colonIdx + 1).trim()
            }
            // 4. Direct class declaration hover (`(class) GameStartInit`)
            if (beforeEq.startsWith("(class)") || beforeEq.startsWith("class ")) {
                return beforeEq.removePrefix("(class)").removePrefix("class ").trim()
            }
            return null
        }

        private fun stripTopLevelEquals(s: String): String {
            var depth = 0
            for (i in s.indices) {
                when (s[i]) {
                    '(', '[', '{', '<' -> depth++
                    ')', ']', '}', '>' -> if (depth > 0) depth--
                    '=' -> if (depth == 0) return s.substring(0, i).trim()
                }
            }
            return s
        }

        private fun findTypeColonIndex(s: String): Int {
            var depth = 0
            for (i in s.indices) {
                when (s[i]) {
                    '(', '[', '{', '<' -> depth++
                    ')', ']', '}', '>' -> if (depth > 0) depth--
                    ':' -> if (depth == 0) {
                        // Distinguish `var: Type` from `Owner:Method(...)` — in EmmyLua hover,
                        // `: ` (followed by space) always introduces the type!
                        if (i + 1 < s.length && s[i + 1].isWhitespace()) {
                            return i
                        }
                    }
                }
            }
            return -1
        }
    }
}
