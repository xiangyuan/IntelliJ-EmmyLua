package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.intention.impl.BaseIntentionAction
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.project.Project
import com.intellij.psi.PsiFile
import com.intellij.psi.util.PsiTreeUtil
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.comment.psi.LuaDocTagField
import com.tang.intellij.lua.psi.LuaIndexExpr
import com.tang.intellij.lua.psi.prefixExpr

/**
 * `Alt+Enter` context action inside any Unity Prefab-bound Lua UI script:
 * jumps straight to the bound `.prefab` asset (or opens a chooser for multi-prefab classes).
 */
class OpenBoundUnityPrefabIntention : BaseIntentionAction() {

    @Volatile
    private var dynamicText: String = "Unity: Open bound Prefab"

    override fun getFamilyName(): String = "Unity Prefab Navigation"

    override fun getText(): String = dynamicText

    override fun startInWriteAction(): Boolean = false

    override fun isAvailable(project: Project, editor: Editor?, psiFile: PsiFile?): Boolean {
        if (editor == null || psiFile == null) return false
        val vf = psiFile.virtualFile ?: return false
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vf) || !LuaAnalysisEngineMode.isLspActive(project)) {
            return false
        }
        val bound = LuaSourceIndexService.getInstance(project).getBoundPrefabsForFile(vf)
        if (bound.isEmpty()) return false

        val links = bound.flatMap { it.second }
        if (links.isEmpty()) return false

        // Trigger on class declaration lines, `---@field` outlet tags, or `self.<Outlet>` accesses
        val elem = psiFile.findElementAt(editor.caretModel.offset.coerceIn(0, psiFile.textLength))
        val outletNames = links.flatMap { l -> l.outlets.map { it.name } + l.sampleOutlets }.toSet()
        val onOutletAccess = elem != null &&
            PsiTreeUtil.getParentOfType(elem, LuaIndexExpr::class.java, false)?.let { idx ->
                idx.prefixExpr.text.trim() == "self" && idx.name in outletNames
            } == true
        val onDocHeader = elem != null &&
            (PsiTreeUtil.getParentOfType(elem, LuaDocTagClass::class.java, false) != null ||
                PsiTreeUtil.getParentOfType(elem, LuaDocTagField::class.java, false) != null)
        val lineNum = editor.document.getLineNumber(editor.caretModel.offset.coerceIn(0, editor.document.textLength))
        val nearClassDecl = lineNum <= 60 || onOutletAccess || onDocHeader
        if (!nearClassDecl) return false

        dynamicText = if (links.size == 1) {
            "Unity: Inspect bound Prefab (${links[0].prefabName}.prefab — Outlets & Hierarchy)"
        } else {
            "Unity: Inspect bound Prefabs (${links.size} prefabs)..."
        }
        return true
    }

    override fun invoke(project: Project, editor: Editor?, psiFile: PsiFile?) {
        val vf = psiFile?.virtualFile ?: return
        val bound = LuaSourceIndexService.getInstance(project).getBoundPrefabsForFile(vf)
        val first = bound.firstOrNull() ?: return
        val links = bound.flatMap { it.second }
        if (links.isEmpty()) return

        val focusOutlet = if (editor != null) {
            val elem = psiFile.findElementAt(editor.caretModel.offset.coerceIn(0, psiFile.textLength))
            val idx = elem?.let { PsiTreeUtil.getParentOfType(it, LuaIndexExpr::class.java, false) }
            if (idx != null && idx.prefixExpr.text.trim() == "self") idx.name else null
        } else {
            null
        }
        LuaUnityPrefabInspectorPopup.show(
            project = project,
            className = first.first,
            prefabs = links,
            initialFocusOutlet = focusOutlet
        )
    }
}

/**
 * `Alt+Enter` cleanup action when hovering a legacy hand-written `---@field Slider UnityEngine.UI.Slider`
 * line whose outlet field is ALREADY auto-bound by the Rust engine from `.prefab` `LuaOutlet`!
 *
 * One click strips all redundant `LuaOutlet` `---@field` lines in the file while preserving
 * non-outlet fields and `---@class` documentation.
 */
class CleanRedundantOutletAnnotationsIntention : BaseIntentionAction() {

    @Volatile
    private var dynamicText: String = "Unity: Remove redundant LuaOutlet ---@field annotations"

    override fun getFamilyName(): String = "Unity LuaOutlet Cleanup"

    override fun getText(): String = dynamicText

    override fun isAvailable(project: Project, editor: Editor?, psiFile: PsiFile?): Boolean {
        if (editor == null || psiFile == null) return false
        val vf = psiFile.virtualFile ?: return false
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vf) || !LuaAnalysisEngineMode.isLspActive(project)) {
            return false
        }
        val elem = psiFile.findElementAt(editor.caretModel.offset.coerceIn(0, psiFile.textLength)) ?: return false
        val currentField = PsiTreeUtil.getParentOfType(elem, LuaDocTagField::class.java, false) ?: return false

        val bound = LuaSourceIndexService.getInstance(project).getBoundPrefabsForFile(vf)
        if (bound.isEmpty()) return false
        val links = bound.flatMap { it.second }
        val autoOutlets = links.flatMap { l -> l.outlets.map { it.name } + l.sampleOutlets }.toSet()
        if (autoOutlets.isEmpty()) return false

        val hoveredName = currentField.name?.trim().orEmpty()
        if (hoveredName !in autoOutlets) return false

        val redundantLines = findRedundantOutletLineNumbers(editor.document.text, autoOutlets)
        if (redundantLines.isEmpty()) return false

        val prefabLabel = links[0].prefabName
        dynamicText = "Unity: Remove ${redundantLines.size} redundant LuaOutlet ---@field annotation(s) (auto-bound from $prefabLabel.prefab)"
        return true
    }

    override fun invoke(project: Project, editor: Editor?, psiFile: PsiFile?) {
        if (editor == null || psiFile == null) return
        val vf = psiFile.virtualFile ?: return
        val links = LuaSourceIndexService.getInstance(project)
            .getBoundPrefabsForFile(vf)
            .flatMap { it.second }
        val autoOutlets = links.flatMap { l -> l.outlets.map { it.name } + l.sampleOutlets }.toSet()
        if (autoOutlets.isEmpty()) return

        val doc = editor.document
        val lineNumbers = findRedundantOutletLineNumbers(doc.text, autoOutlets)
        if (lineNumbers.isEmpty()) return

        WriteCommandAction.runWriteCommandAction(project, dynamicText, null, {
            // Delete from bottom to top so line offsets stay valid
            for (lineIdx in lineNumbers.asReversed()) {
                if (lineIdx < 0 || lineIdx >= doc.lineCount) continue
                val start = doc.getLineStartOffset(lineIdx)
                val end = if (lineIdx + 1 < doc.lineCount) {
                    doc.getLineStartOffset(lineIdx + 1)
                } else {
                    doc.getLineEndOffset(lineIdx)
                }
                doc.deleteString(start, end)
            }
        })
    }

    companion object {
        private val DOC_FIELD_REGEX = Regex("""^\s*---@field\s+(?:(?:public|private|protected|package)\s+)?([A-Za-z_][A-Za-z0-9_]*)\??\b""")

        fun findRedundantOutletLineNumbers(text: String, autoOutlets: Set<String>): List<Int> {
            val out = mutableListOf<Int>()
            text.lines().forEachIndexed { idx, line ->
                val m = DOC_FIELD_REGEX.find(line) ?: return@forEachIndexed
                val fieldName = m.groupValues[1]
                if (fieldName in autoOutlets) {
                    out.add(idx)
                }
            }
            return out
        }
    }
}
