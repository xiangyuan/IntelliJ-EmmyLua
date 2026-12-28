package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.navigation.actions.GotoDeclarationHandler
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.util.SystemInfo
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiWhiteSpace
import com.intellij.psi.util.PsiTreeUtil
import com.tang.intellij.lua.comment.psi.LuaDocPsiElement
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.comment.psi.LuaDocTagField
import com.tang.intellij.lua.project.LuaSettings
import com.tang.intellij.lua.psi.*

/**
 * Primary Go-To-Definition handler for Rust LSP mode (covers Cmd+B, Cmd+Click, and Cmd+Hover
 * across both IntelliJ IDEA and JetBrains Rider 2026.2/2026.3):
 *
 * Note: Legacy EmmyLua PSI nodes (`LuaIndexExpr`, `LuaNameExpr`) implement `PsiNamedElement`,
 * which causes IntelliJ's `TargetsKt.declaredReferencedData` to stop before reaching `PsiFile`
 * where `LspImplicitReferenceProvider` is registered. Returning resolved Rust LSP targets
 * directly from this `GotoDeclarationHandler` ensures reliable navigation and Cmd+Hover
 * underlining for ALL Lua code, plus transparent redirection from `.d.lua` stubs straight
 * into real `.cs` / `.lua` / `.proto` / `.prefab` / config files!
 */
class LuaCrossLangGotoHandler : GotoDeclarationHandler {

    override fun getGotoDeclarationTargets(
        sourceElement: PsiElement?,
        offset: Int,
        editor: Editor?
    ): Array<PsiElement>? {
        if (sourceElement == null || !sourceElement.isValid) return null
        if (sourceElement is PsiWhiteSpace) return null
        val psiFile = sourceElement.containingFile ?: return null
        val vFile = psiFile.virtualFile ?: return null
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vFile)) return null

        val project = sourceElement.project
        if (!LuaAnalysisEngineMode.isLspActive(project)) return null

        val sourceIndex = LuaSourceIndexService.getInstance(project)

        // 1. Direct string-literal navigation (`require`, `import`, `GetMgr("Bag")`, `FindUI("Root/Btn")`, `pb.decode(...)`)
        val literalExpr = PsiTreeUtil.getParentOfType(sourceElement, LuaLiteralExpr::class.java, false)
        if (literalExpr != null && literalExpr.kind == LuaLiteralKind.String) {
            val strVal = literalExpr.stringValue
            val callExpr = PsiTreeUtil.getParentOfType(literalExpr, LuaCallExpr::class.java)
            if (callExpr != null && strVal.isNotEmpty()) {
                val callKey = extractCallName(callExpr)
                if (callKey != null) {
                    val shortCall = callKey.substringAfterLast('.').substringAfterLast(':')
                    if (LuaSettings.isRequireLikeFunctionName(shortCall) ||
                        shortCall in setOf("require", "import", "include", "dofile", "LoadLua")
                    ) {
                        val modFile = sourceIndex.resolveLuaModule(strVal)
                        if (modFile != null) {
                            sourceIndex.resolveToPsiElement(IndexedSourceLocation(modFile, 1, "lua_module"))
                                ?.let { return arrayOf(it) }
                        }
                    }

                    val strLoc = sourceIndex.resolveStringTarget(callKey, strVal)
                    if (strLoc != null) {
                        sourceIndex.resolveToPsiElement(strLoc)?.let { return arrayOf(it) }
                    }
                }
            }
        }

        // Skip non-navigable punctuation and control-flow keywords (allow identifiers, `self`, strings, doc refs)
        if (!isPotentiallyNavigableToken(sourceElement, literalExpr != null)) {
            return null
        }

        // 2. Direct `CS.Namespace.Type[.Member]` navigation straight to `.cs`
        val csChain = extractCsChainAt(sourceElement)
        if (csChain != null) {
            val csLoc = sourceIndex.resolveSymbol(csChain)
            if (csLoc != null) {
                sourceIndex.resolveToPsiElement(csLoc)?.let { return arrayOf(it) }
            }
        }

        // 3. Query Rust LSP `textDocument/definition` directly!
        //    - If LSP returns a generated `.d.lua` stub, transparently redirect via `-- @emmy-source:`
        //      to the real `.cs` / `.lua` / `.proto` / `.prefab` file (or fall back to the stub for DLL-only types).
        //    - If LSP returns a real user `.lua` / `.lua.txt` file, resolve and return its PsiElement directly!
        val doc = editor?.document ?: FileDocumentManager.getInstance().getDocument(vFile)
        val elemRange = sourceElement.textRange
        val effectiveOffset = when {
            doc == null -> -1
            elemRange != null && offset in elemRange.startOffset until elemRange.endOffset -> offset
            elemRange != null -> elemRange.startOffset.coerceIn(0, doc.textLength)
            offset in 0..doc.textLength -> offset
            else -> -1
        }
        if (doc != null && effectiveOffset >= 0) {
            val line = doc.getLineNumber(effectiveOffset)
            val col = effectiveOffset - doc.getLineStartOffset(line)
            val lspTargets = LuaLspLifecycleBridge.instance.resolveDefinitionViaLsp(project, vFile, line, col)

            if (lspTargets.isNotEmpty()) {
                val resolvedElements = mutableListOf<PsiElement>()
                var allSelfDefinition = true

                for (target in lspTargets) {
                    if (sourceIndex.isGeneratedStubFile(target.file)) {
                        val realLoc = sourceIndex.extractEmmySourceMarker(target.file, target.zeroBasedLine)
                        val realElem = realLoc?.let { sourceIndex.resolveToPsiElement(it) }
                        if (realElem != null) {
                            val realFile = realElem.containingFile?.virtualFile
                            val realZeroLine = (realLoc.line - 1).coerceAtLeast(0)
                            val redirectsToSelf = realFile == vFile && realZeroLine == line
                            if (!redirectsToSelf) {
                                allSelfDefinition = false
                                resolvedElements.add(liftToNavigableDeclaration(realElem))
                            }
                        } else {
                            // DLL-only Unity type (e.g. CS.UnityEngine.GameObject) -> open generated stub API
                            allSelfDefinition = false
                            sourceIndex.resolveVirtualFilePosition(
                                target.file,
                                target.zeroBasedLine,
                                target.zeroBasedCharacter
                            )?.let { resolvedElements.add(liftToNavigableDeclaration(it)) }
                        }
                    } else {
                        val isSelf = target.file == vFile && target.zeroBasedLine == line
                        if (!isSelf) {
                            allSelfDefinition = false
                            sourceIndex.resolveVirtualFilePosition(
                                target.file,
                                target.zeroBasedLine,
                                target.zeroBasedCharacter
                            )?.let { resolvedElements.add(liftToNavigableDeclaration(it)) }
                        }
                    }
                }

                if (resolvedElements.isNotEmpty()) {
                    return resolvedElements.distinct().toTypedArray()
                }
                if (allSelfDefinition) {
                    return null
                }
            }
        }

        // 4. Unannotated cross-file Lua fallback via `source_index.json` when LSP cannot infer receiver type
        val identText = sourceElement.text.trim()
        if (identText.isEmpty() || !identText.first().let { it.isLetter() || it == '_' }) {
            return null
        }

        val currentRel = project.basePath?.let { base ->
            val normFile = vFile.path.replace('\\', '/')
            val normBase = base.replace('\\', '/').trimEnd('/')
            if (normFile.startsWith(normBase, ignoreCase = SystemInfo.isWindows)) {
                normFile.substring(normBase.length).trimStart('/')
            } else {
                normFile
            }
        }

        val indexExpr = sourceElement.parent as? LuaIndexExpr
        if (indexExpr != null && indexExpr.id == sourceElement) {
            val prefixText = indexExpr.prefixExpr.text.trim()
            val sep = if (indexExpr.colon != null) ":" else "."
            val qualified = "$prefixText$sep$identText"
            sourceIndex.resolveSymbol(qualified)?.let { loc ->
                sourceIndex.resolveToPsiElement(loc)?.let {
                    return arrayOf(liftToNavigableDeclaration(it))
                }
            }

            // Fallback: unannotated receiver `param:Move()` -> find real cross-file method declarations
            val candidates = sourceIndex.resolveMemberCandidates(identText)
                .filterNot {
                    it.file == currentRel && doc != null && effectiveOffset >= 0 &&
                        it.line == doc.getLineNumber(effectiveOffset) + 1
                }
            val resolved = candidates
                .mapNotNull { sourceIndex.resolveToPsiElement(it)?.let(::liftToNavigableDeclaration) }
                .distinct()
            if (resolved.isNotEmpty()) {
                return resolved.toTypedArray()
            }
        } else {
            sourceIndex.resolveSymbol(identText)?.let { loc ->
                if (!(loc.file == currentRel && doc != null && effectiveOffset >= 0 &&
                        loc.line == doc.getLineNumber(effectiveOffset) + 1)
                ) {
                    sourceIndex.resolveToPsiElement(loc)?.let {
                        return arrayOf(liftToNavigableDeclaration(it))
                    }
                }
            }
        }

        return null
    }

    private fun isPotentiallyNavigableToken(element: PsiElement, isStringLiteral: Boolean): Boolean {
        if (isStringLiteral) return true
        if (PsiTreeUtil.getParentOfType(element, LuaDocPsiElement::class.java, false) != null) {
            val text = element.text.trim()
            return text.isNotEmpty() && text.first().let { it.isLetter() || it == '_' }
        }
        val text = element.text.trim()
        if (text.isEmpty()) return false
        val first = text.first()
        if (!(first.isLetter() || first == '_')) return false
        return text !in NON_NAVIGABLE_KEYWORDS
    }

    /**
     * Lifts a leaf PSI token inside a Lua declaration to its enclosing declaration element
     * so Cmd+Hover shows clean symbol presentation and Cmd+Click/Cmd+B lands on the symbol name.
     */
    private fun liftToNavigableDeclaration(leaf: PsiElement): PsiElement {
        val parent = leaf.parent ?: return leaf
        val decl = PsiTreeUtil.getParentOfType(
            leaf,
            LuaClassMethodDef::class.java,
            LuaFuncDef::class.java,
            LuaLocalFuncDef::class.java,
            LuaNameDef::class.java,
            LuaParamNameDef::class.java,
            LuaTableField::class.java,
            LuaDocTagClass::class.java,
            LuaDocTagField::class.java
        )
        if (decl != null) {
            // Only lift if `decl` starts on the same line as `leaf` (don't lift body tokens to outer function!)
            val doc = FileDocumentManager.getInstance().getDocument(leaf.containingFile.virtualFile ?: return leaf)
            if (doc != null) {
                val leafLine = doc.getLineNumber(leaf.textOffset.coerceIn(0, doc.textLength))
                val declLine = doc.getLineNumber(decl.textOffset.coerceIn(0, doc.textLength))
                if (leafLine == declLine) {
                    return decl
                }
            }
        }
        return if (parent is LuaNameExpr || parent is LuaIndexExpr) parent else leaf
    }

    private fun extractCallName(callExpr: LuaCallExpr): String? {
        val callee = callExpr.expr
        return when (callee) {
            is LuaNameExpr -> callee.name
            is LuaIndexExpr -> {
                val prefix = callee.prefixExpr.text.trim()
                val name = callee.name ?: return null
                val sep = if (callee.colon != null) ":" else "."
                "$prefix$sep$name"
            }
            else -> null
        }
    }

    /**
     * If `sourceElement` is part of a `CS.Namespace.Type[.Member]` expression, returns the exact
     * chain up to the clicked identifier (e.g. clicking `CombatService` inside
     * `CS.MyGame.CombatService.CalcDamage` returns `"CS.MyGame.CombatService"`).
     */
    private fun extractCsChainAt(element: PsiElement): String? {
        val parent = element.parent
        val expr: LuaExpr = when {
            parent is LuaIndexExpr && parent.id == element -> parent
            parent is LuaNameExpr -> parent
            else -> return null
        }
        val raw = expr.text.replace(Regex("\\s+"), "")
        return if (raw.startsWith("CS.")) raw else null
    }

    companion object {
        private val NON_NAVIGABLE_KEYWORDS = setOf(
            "and", "break", "do", "else", "elseif", "end", "false", "for",
            "function", "goto", "if", "in", "local", "nil", "not", "or",
            "repeat", "return", "then", "true", "until", "while"
        )
    }
}
