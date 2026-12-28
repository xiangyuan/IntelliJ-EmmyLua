package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.daemon.LineMarkerInfo
import com.intellij.codeInsight.daemon.LineMarkerProvider
import com.intellij.icons.AllIcons
import com.intellij.openapi.editor.markup.GutterIconRenderer
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.ui.popup.PopupStep
import com.intellij.openapi.ui.popup.util.BaseListPopupStep
import com.intellij.psi.PsiElement
import com.intellij.ui.awt.RelativePoint
import com.tang.intellij.lua.psi.LuaLocalDef
import com.tang.intellij.lua.psi.LuaNameDef
import java.awt.event.MouseEvent

/**
 * Adds a clickable Unity Prefab gutter icon next to any Lua UI class bound to one or more
 * Unity `.prefab` / `.unity` assets via `UILuaPath` / `LuaPath` / `LuaOutlet`.
 *
 * Hovering previews the bound Prefab file(s) and `LuaOutlet` field names; clicking jumps
 * straight to the `.prefab` binding line (or opens a chooser when multiple prefabs bind the class).
 */
class LuaUnityGutterLineMarkerProvider : LineMarkerProvider {

    override fun getLineMarkerInfo(element: PsiElement): LineMarkerInfo<*>? {
        // Attach strictly to leaf identifier token of `local Foo = Class("Foo")` or `Foo = Class("Foo")`
        // (IntelliJ platform guidelines require LineMarkerInfo to anchor on a leaf PSI element).
        val parent = element.parent ?: return null
        if (parent !is LuaNameDef) return null
        if (parent.firstChild != element) return null

        val grandParent = parent.parent
        val isTopLevelClassDecl = grandParent is LuaLocalDef ||
            grandParent?.javaClass?.simpleName?.contains("Assign") == true
        if (!isTopLevelClassDecl) return null

        val psiFile = element.containingFile ?: return null
        val vFile = psiFile.virtualFile ?: return null
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vFile)) return null

        val project = element.project
        if (!LuaAnalysisEngineMode.isLspActive(project)) return null

        val className = element.text?.trim().orEmpty()
        if (className.length < 2 || !className.first().isUpperCase()) return null

        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val prefabs = sourceIndex.getBoundPrefabs(className)
        if (prefabs.isEmpty()) return null

        val tooltip = buildTooltip(className, prefabs)
        return LineMarkerInfo(
            element,
            element.textRange,
            AllIcons.Nodes.Module,
            { tooltip },
            { mouseEvent, elt -> navigateToPrefabs(elt.project, prefabs, mouseEvent) },
            GutterIconRenderer.Alignment.LEFT,
            { "Unity Prefab binding for $className" }
        )
    }

    private fun buildTooltip(className: String, prefabs: List<PrefabClassLinkData>): String {
        if (prefabs.size == 1) {
            val p = prefabs[0]
            val outlets = if (p.sampleOutlets.isNotEmpty()) {
                val more = if (p.outletCount > p.sampleOutlets.size) ", ..." else ""
                "\nLuaOutlet (${p.outletCount}): ${p.sampleOutlets.joinToString(", ")}$more"
            } else {
                ""
            }
            return "$className ⇄ ${p.prefabName}.prefab (${p.file}:${p.line})$outlets\nClick to open Prefab"
        }
        val names = prefabs.joinToString(", ") { "${it.prefabName}.prefab" }
        val totalOutlets = prefabs.maxOfOrNull { it.outletCount } ?: 0
        return "$className ⇄ ${prefabs.size} Unity Prefabs ($names, $totalOutlets LuaOutlet fields)\nClick to choose Prefab"
    }

    private fun navigateToPrefabs(
        project: com.intellij.openapi.project.Project,
        prefabs: List<PrefabClassLinkData>,
        mouseEvent: MouseEvent?
    ) {
        if (project.isDisposed) return
        val sourceIndex = LuaSourceIndexService.getInstance(project)
        if (prefabs.size == 1) {
            openPrefabLink(project, sourceIndex, prefabs[0])
            return
        }

        val step = object : BaseListPopupStep<PrefabClassLinkData>("Navigate to Unity Prefab", prefabs) {
            override fun getTextFor(value: PrefabClassLinkData): String {
                val suffix = if (value.outletCount > 0) " (${value.outletCount} outlets)" else ""
                return "${value.prefabName}.prefab$suffix — ${value.file}"
            }

            override fun getIconFor(value: PrefabClassLinkData) = AllIcons.Nodes.Module

            override fun onChosen(selectedValue: PrefabClassLinkData, finalChoice: Boolean): PopupStep<*>? {
                return doFinalStep { openPrefabLink(project, sourceIndex, selectedValue) }
            }
        }
        val popup = JBPopupFactory.getInstance().createListPopup(step)
        if (mouseEvent != null && mouseEvent.component != null && mouseEvent.component.isShowing) {
            popup.show(RelativePoint(mouseEvent))
        } else {
            popup.showCenteredInCurrentWindow(project)
        }
    }

    private fun openPrefabLink(
        project: com.intellij.openapi.project.Project,
        sourceIndex: LuaSourceIndexService,
        link: PrefabClassLinkData
    ) {
        val elem = sourceIndex.resolveToPsiElement(
            IndexedSourceLocation(file = link.file, line = link.line, kind = "prefab_outlet")
        )
        val vFile = elem?.containingFile?.virtualFile ?: return
        OpenFileDescriptor(project, vFile, (link.line - 1).coerceAtLeast(0), 0).navigate(true)
    }
}
