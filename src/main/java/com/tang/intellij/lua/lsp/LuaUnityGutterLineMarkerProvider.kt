package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.daemon.LineMarkerInfo
import com.intellij.codeInsight.daemon.LineMarkerProviderDescriptor
import com.intellij.icons.AllIcons
import com.intellij.openapi.editor.markup.GutterIconRenderer
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.progress.ProgressManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.ui.popup.PopupStep
import com.intellij.openapi.ui.popup.util.BaseListPopupStep
import com.intellij.openapi.util.text.StringUtil
import com.intellij.psi.PsiElement
import com.intellij.psi.util.PsiTreeUtil
import com.intellij.ui.awt.RelativePoint
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.lang.LuaIcons
import com.tang.intellij.lua.psi.*
import java.awt.event.MouseEvent
import javax.swing.Icon

/**
 * Unified professional gutter icon suite for Rust LSP mode (works identically on Rider & IDEA
 * 2026.2 and 2026.3 without relying on unsupported LSP TypeHierarchy requests):
 *
 * 1. **Unity Prefab Binding** (`LuaIcons.UNITY_PREFAB`): shown on every Lua UI class bound to
 *    one or more `.prefab` / `.unity` assets, with a rich HTML tooltip previewing the bound
 *    Prefab(s), controller type, and auto-bound `LuaOutlet` component table + 1-click navigation.
 * 2. **C# -> Lua Entrypoint** (`LuaIcons.CSHARP_BRIDGE`): shown on Lua lifecycle/callback methods
 *    invoked from Unity C# (`Awake`, `OnInitialize`, `OnShow`, `OnHide`, `OnFinalize`,
 *    `RunEverySecond`, `OnPointerDown`, etc.), with 1-click jump straight into the C# call site!
 * 3. **Class Subclasses (`↓`)** (`AllIcons.Gutter.OverridenMethod`): shown on any base Lua class
 *    (`Class("Sub", Base)` or `---@class Sub : Base`), with 1-click subclass chooser popup.
 * 4. **Method Overrides (`↑`) & Overridden By (`↓`)**: shown on overridden & base Lua methods
 *    with instant cross-file navigation.
 */
class LuaUnityGutterLineMarkerProvider : LineMarkerProviderDescriptor() {

    override fun getName(): String = "EmmyLua: Unity Prefab, C# Bridge & OOP Hierarchy"

    override fun getIcon(): Icon = LuaIcons.UNITY_PREFAB

    override fun getLineMarkerInfo(element: PsiElement): LineMarkerInfo<*>? = null

    override fun collectSlowLineMarkers(
        elements: List<PsiElement>,
        result: MutableCollection<in LineMarkerInfo<*>>
    ) {
        val first = elements.firstOrNull() ?: return
        val psiFile = first.containingFile ?: return
        val vFile = psiFile.virtualFile ?: return
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vFile)) return

        val project = psiFile.project
        if (!LuaAnalysisEngineMode.isLspActive(project)) return

        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val currentRel = sourceIndex.toRelativePosixPath(vFile)

        // Track classes that have a concrete code declaration (`local Foo = ...` or `Foo = ...`)
        // in this file so we anchor class markers there instead of duplicating on `---@class Foo`.
        val codeDeclaredClassesInFile = HashSet<String>()
        for (el in elements) {
            if (el.firstChild != null) continue
            extractCodeClassDeclName(el)?.let { codeDeclaredClassesInFile.add(it) }
        }

        val emittedClassPrefabs = HashSet<String>()
        val emittedClassSubs = HashSet<String>()

        for (element in elements) {
            ProgressManager.checkCanceled()
            // IntelliJ platform guidelines require LineMarkerInfo to anchor strictly on leaf elements.
            if (element.firstChild != null) continue

            // --- A. Class Declarations (`local Foo = Class(...)`, `Foo = Class(...)`, or pure `---@class Foo`) ---
            val codeClassName = extractCodeClassDeclName(element)
            val docClassName = if (codeClassName == null) extractPureDocClassDeclName(element, codeDeclaredClassesInFile) else null
            val className = codeClassName ?: docClassName
            if (className != null) {
                val prefabs = sourceIndex.getBoundPrefabs(className)
                if (prefabs.isNotEmpty() && emittedClassPrefabs.add(className)) {
                    val tooltip = buildPrefabTooltip(className, prefabs)
                    result.add(
                        LineMarkerInfo(
                            element,
                            element.textRange,
                            LuaIcons.UNITY_PREFAB,
                            { tooltip },
                            { mouseEvent, elt ->
                                LuaUnityPrefabInspectorPopup.show(
                                    project = elt.project,
                                    className = className,
                                    prefabs = prefabs,
                                    mouseEvent = mouseEvent
                                )
                            },
                            GutterIconRenderer.Alignment.LEFT,
                            { "Unity Prefab binding for $className" }
                        )
                    )
                }

                val subclasses = sourceIndex.getAllSubclasses(className)
                if (subclasses.isNotEmpty() && emittedClassSubs.add(className)) {
                    val tooltip = buildSubclassesTooltip(className, subclasses)
                    result.add(
                        LineMarkerInfo(
                            element,
                            element.textRange,
                            AllIcons.Gutter.OverridenMethod,
                            { tooltip },
                            { mouseEvent, elt ->
                                navigateToLocations(
                                    project = elt.project,
                                    title = "Subclasses of $className (${subclasses.size})",
                                    items = subclasses.map { (subName, loc) ->
                                        NavChoice(
                                            label = subName,
                                            detail = "${loc.file}:${loc.line}",
                                            location = loc,
                                            icon = LuaIcons.CLASS
                                        )
                                    },
                                    mouseEvent = mouseEvent
                                )
                            },
                            GutterIconRenderer.Alignment.RIGHT,
                            { "Subclasses of $className" }
                        )
                    )
                }
                continue
            }

            // --- B. Class Method Declarations (`function Owner:Method(...)` / `function Owner.Method(...)`) ---
            val methodParent = element.parent as? LuaClassMethodName
            if (methodParent != null && methodParent.id == element) {
                val methodName = element.text?.trim().orEmpty()
                val ownerName = extractMethodOwnerName(methodParent)
                if (methodName.isEmpty() || ownerName.isEmpty()) continue

                // 1. Upward override arrow (`Overrides BaseClass:Method`)
                val superOverrides = sourceIndex.findSuperMethodOverrides(ownerName, methodName)
                    .filterNot { (_, loc) -> isSameFileLocation(loc, currentRel, element) }
                if (superOverrides.isNotEmpty()) {
                    val tooltip = buildSuperOverrideTooltip(methodName, superOverrides)
                    result.add(
                        LineMarkerInfo(
                            element,
                            element.textRange,
                            AllIcons.Gutter.OverridingMethod,
                            { tooltip },
                            { mouseEvent, elt ->
                                navigateToLocations(
                                    project = elt.project,
                                    title = "Super implementations of $methodName",
                                    items = superOverrides.map { (supName, loc) ->
                                        NavChoice(
                                            label = "$supName:$methodName",
                                            detail = "${loc.file}:${loc.line}",
                                            location = loc,
                                            icon = LuaIcons.CLASS_METHOD
                                        )
                                    },
                                    mouseEvent = mouseEvent
                                )
                            },
                            GutterIconRenderer.Alignment.LEFT,
                            { "Overrides method in superclass" }
                        )
                    )
                }

                // 2. Downward overridden arrow (`Overridden in N subclasses`)
                val subOverrides = sourceIndex.findOverridingSubclassMethods(ownerName, methodName)
                    .filterNot { (_, loc) -> isSameFileLocation(loc, currentRel, element) }
                if (subOverrides.isNotEmpty()) {
                    val tooltip = buildSubOverrideTooltip(ownerName, methodName, subOverrides)
                    result.add(
                        LineMarkerInfo(
                            element,
                            element.textRange,
                            AllIcons.Gutter.OverridenMethod,
                            { tooltip },
                            { mouseEvent, elt ->
                                navigateToLocations(
                                    project = elt.project,
                                    title = "Overriding methods of $ownerName:$methodName (${subOverrides.size})",
                                    items = subOverrides.map { (subName, loc) ->
                                        NavChoice(
                                            label = "$subName:$methodName",
                                            detail = "${loc.file}:${loc.line}",
                                            location = loc,
                                            icon = LuaIcons.CLASS_METHOD
                                        )
                                    },
                                    mouseEvent = mouseEvent
                                )
                            },
                            GutterIconRenderer.Alignment.RIGHT,
                            { "Overridden in subclasses" }
                        )
                    )
                }

                // 3. C# -> Lua Bridge Entrypoint (`UILuaDialog.cs:259 -> OnInitialize`)
                val csSites = sourceIndex.getCsCallbackSites(methodName)
                if (csSites.isNotEmpty()) {
                    val tooltip = buildCsCallbackTooltip(methodName, csSites)
                    result.add(
                        LineMarkerInfo(
                            element,
                            element.textRange,
                            LuaIcons.CSHARP_BRIDGE,
                            { tooltip },
                            { mouseEvent, elt ->
                                navigateToLocations(
                                    project = elt.project,
                                    title = "C# callers invoking Lua '$methodName' (${csSites.size})",
                                    items = csSites.map { site ->
                                        val clsPrefix = site.csClass?.let { "$it — " }.orEmpty()
                                        NavChoice(
                                            label = "${site.file.substringAfterLast('/')}:${site.line}",
                                            detail = "$clsPrefix${site.snippet}",
                                            location = IndexedSourceLocation(site.file, site.line, "cs_callback"),
                                            icon = LuaIcons.CSHARP
                                        )
                                    },
                                    mouseEvent = mouseEvent
                                )
                            },
                            GutterIconRenderer.Alignment.LEFT,
                            { "Invoked from C# ($methodName)" }
                        )
                    )
                }
            }
        }
    }

    /**
     * Matches the leaf identifier of a top-level Lua class declaration:
     * - `local Foo = Class("Foo")`  -> PSI: `LuaLocalDef -> LuaNameList -> LuaNameDef -> ID`
     * - `Foo = Class("Foo")`        -> PSI: `LuaAssignStat -> LuaVarList -> LuaNameExpr -> ID`
     */
    private fun extractCodeClassDeclName(leaf: PsiElement): String? {
        val parent = leaf.parent ?: return null
        if (parent.firstChild != leaf) return null

        val isTopLevelDecl = when (parent) {
            is LuaNameDef -> {
                val nameList = parent.parent as? LuaNameList
                val localDef = nameList?.parent as? LuaLocalDef
                localDef != null && isTopLevelStatement(localDef)
            }
            is LuaNameExpr -> {
                val varList = parent.parent as? LuaVarList
                val assignStat = varList?.parent as? LuaAssignStat
                assignStat != null && isTopLevelStatement(assignStat)
            }
            else -> false
        }
        if (!isTopLevelDecl) return null

        val name = leaf.text?.trim().orEmpty()
        if (name.length < 2 || !(name.first().isLetter() || name.first() == '_')) return null
        return name
    }

    /**
     * Matches pure doc class declarations (`---@class IUILuaDialog`) when the file does not
     * already have a matching code declaration (`local IUILuaDialog = ...`).
     */
    private fun extractPureDocClassDeclName(
        leaf: PsiElement,
        codeDeclaredClassesInFile: Set<String>
    ): String? {
        val docClass = leaf.parent as? LuaDocTagClass ?: return null
        if (docClass.id != leaf) return null
        val name = leaf.text?.trim().orEmpty()
        if (name.length < 2 || name in codeDeclaredClassesInFile) return null
        return name
    }

    private fun isTopLevelStatement(stmt: PsiElement): Boolean {
        val p = stmt.parent ?: return false
        return p is LuaPsiFile || (p is LuaBlock && p.parent is LuaPsiFile)
    }

    private fun extractMethodOwnerName(methodNameNode: LuaClassMethodName): String {
        val expr = methodNameNode.expr
        val raw = expr.text?.replace(Regex("\\s+"), "").orEmpty()
        return raw.substringAfterLast('.')
    }

    private fun isSameFileLocation(
        loc: IndexedSourceLocation,
        currentRel: String?,
        anchor: PsiElement
    ): Boolean {
        if (currentRel == null || !loc.file.equals(currentRel, ignoreCase = true)) return false
        val doc = com.intellij.openapi.fileEditor.FileDocumentManager.getInstance()
            .getDocument(anchor.containingFile?.virtualFile ?: return false) ?: return false
        val line1 = doc.getLineNumber(anchor.textOffset.coerceIn(0, doc.textLength)) + 1
        return kotlin.math.abs(line1 - loc.line) <= 1
    }

    private fun buildPrefabTooltip(className: String, prefabs: List<PrefabClassLinkData>): String {
        val sb = StringBuilder("<html><body style='margin:2px 4px;'>")
        if (prefabs.size == 1) {
            val p = prefabs[0]
            sb.append("<b>").append(esc(className)).append("</b> ⇄ <b>")
                .append(esc(p.prefabName)).append(".prefab</b>")
            if (!p.controllerType.isNullOrBlank()) {
                sb.append(" <span style='color:gray;'>(")
                    .append(esc(p.controllerType.substringAfterLast('.'))).append(")</span>")
            }
            sb.append("<br/><span style='color:gray;font-size:95%;'>")
                .append(esc(p.file)).append(":").append(p.line).append("</span>")

            if (p.outlets.isNotEmpty()) {
                sb.append("<br/><br/><b>Auto-bound LuaOutlets (").append(p.outletCount).append("):</b>")
                sb.append("<table cellpadding='1' cellspacing='0' style='margin-top:2px;'>")
                val shown = p.outlets.take(24)
                for (o in shown) {
                    val shortType = o.componentType.substringAfterLast('.')
                    sb.append("<tr><td><code>").append(esc(o.name))
                        .append("</code></td><td style='padding-left:8px;color:#589DF6;'>")
                        .append(esc(shortType)).append("</td></tr>")
                }
                sb.append("</table>")
                if (p.outletCount > shown.size) {
                    sb.append("<span style='color:gray;'>… and ")
                        .append(p.outletCount - shown.size).append(" more fields</span>")
                }
            } else if (p.sampleOutlets.isNotEmpty()) {
                val more = if (p.outletCount > p.sampleOutlets.size) ", …" else ""
                sb.append("<br/>LuaOutlet (").append(p.outletCount).append("): ")
                    .append(esc(p.sampleOutlets.joinToString(", "))).append(more)
            }
            sb.append("<br/><span style='color:gray;font-size:90%;'>Click gutter icon to open Unity Prefab Inspector (All Outlets &amp; UI Hierarchy)</span>")
        } else {
            val totalOutlets = prefabs.maxOfOrNull { it.outletCount } ?: 0
            sb.append("<b>").append(esc(className)).append("</b> ⇄ <b>")
                .append(prefabs.size).append(" Unity Prefabs</b>")
            if (totalOutlets > 0) {
                sb.append(" <span style='color:gray;'>(up to ").append(totalOutlets).append(" outlets)</span>")
            }
            sb.append("<ul style='margin:4px 0 4px 16px;padding:0;'>")
            for (p in prefabs.take(8)) {
                sb.append("<li><b>").append(esc(p.prefabName)).append(".prefab</b>")
                if (p.outletCount > 0) sb.append(" (").append(p.outletCount).append(" outlets)")
                sb.append("</li>")
            }
            sb.append("</ul>")
            sb.append("<span style='color:gray;font-size:90%;'>Click gutter icon to open Unity Prefab Inspector</span>")
        }
        sb.append("</body></html>")
        return sb.toString()
    }

    private fun buildSubclassesTooltip(
        className: String,
        subclasses: List<Pair<String, IndexedSourceLocation>>
    ): String {
        val preview = subclasses.take(8).joinToString(", ") { esc(it.first) }
        val more = if (subclasses.size > 8) ", … (+${subclasses.size - 8})" else ""
        return "<html><b>Subclassed by ${subclasses.size} class(es):</b><br/>$preview$more" +
            "<br/><span style='color:gray;font-size:90%;'>Click to navigate</span></html>"
    }

    private fun buildSuperOverrideTooltip(
        methodName: String,
        supers: List<Pair<String, IndexedSourceLocation>>
    ): String {
        val sb = StringBuilder("<html>")
        for ((idx, pair) in supers.take(4).withIndex()) {
            if (idx > 0) sb.append("<br/>")
            val (supName, loc) = pair
            sb.append("Overrides <b>").append(esc(supName)).append(":").append(esc(methodName))
                .append("</b> <span style='color:gray;'>(")
                .append(esc(loc.file.substringAfterLast('/'))).append(":").append(loc.line)
                .append(")</span>")
        }
        sb.append("<br/><span style='color:gray;font-size:90%;'>Click to go to super method</span></html>")
        return sb.toString()
    }

    private fun buildSubOverrideTooltip(
        ownerName: String,
        methodName: String,
        subs: List<Pair<String, IndexedSourceLocation>>
    ): String {
        val preview = subs.take(8).joinToString(", ") { esc(it.first) }
        val more = if (subs.size > 8) ", … (+${subs.size - 8})" else ""
        return "<html><b>${esc(ownerName)}:${esc(methodName)}</b> overridden in <b>${subs.size}</b> subclass(es):<br/>" +
            "$preview$more<br/><span style='color:gray;font-size:90%;'>Click to navigate</span></html>"
    }

    private fun buildCsCallbackTooltip(
        methodName: String,
        sites: List<CsCallbackSiteData>
    ): String {
        val sb = StringBuilder("<html><b>C# → Lua Entrypoint:</b> <code>")
            .append(esc(methodName)).append("</code><ul style='margin:4px 0 4px 16px;padding:0;'>")
        for (site in sites.take(6)) {
            val shortFile = site.file.substringAfterLast('/')
            sb.append("<li><b>").append(esc(shortFile)).append(":").append(site.line).append("</b>")
            if (site.snippet.isNotBlank()) {
                sb.append(" — <code>").append(esc(site.snippet.take(80))).append("</code>")
            }
            sb.append("</li>")
        }
        sb.append("</ul><span style='color:gray;font-size:90%;'>Click to jump to C# caller</span></html>")
        return sb.toString()
    }

    private fun esc(s: String): String = StringUtil.escapeXmlEntities(s)

    private data class NavChoice(
        val label: String,
        val detail: String,
        val location: IndexedSourceLocation,
        val icon: Icon
    )

    private fun navigateToLocations(
        project: Project,
        title: String,
        items: List<NavChoice>,
        mouseEvent: MouseEvent?
    ) {
        if (project.isDisposed || items.isEmpty()) return
        val sourceIndex = LuaSourceIndexService.getInstance(project)
        if (items.size == 1) {
            openLocation(project, sourceIndex, items[0].location)
            return
        }

        val step = object : BaseListPopupStep<NavChoice>(title, items) {
            override fun getTextFor(value: NavChoice): String =
                if (value.detail.isNotBlank()) "${value.label}  —  ${value.detail}" else value.label

            override fun getIconFor(value: NavChoice): Icon = value.icon

            override fun isSpeedSearchEnabled(): Boolean = true

            override fun onChosen(selectedValue: NavChoice, finalChoice: Boolean): PopupStep<*>? {
                return doFinalStep { openLocation(project, sourceIndex, selectedValue.location) }
            }
        }
        val popup = JBPopupFactory.getInstance().createListPopup(step)
        if (mouseEvent != null && mouseEvent.component != null && mouseEvent.component.isShowing) {
            popup.show(RelativePoint(mouseEvent))
        } else {
            popup.showCenteredInCurrentWindow(project)
        }
    }

    companion object {
        fun navigateToPrefabs(
            project: Project,
            prefabs: List<PrefabClassLinkData>,
            mouseEvent: MouseEvent?
        ) {
            if (project.isDisposed || prefabs.isEmpty()) return
            val sourceIndex = LuaSourceIndexService.getInstance(project)
            if (prefabs.size == 1) {
                openLocation(
                    project,
                    sourceIndex,
                    IndexedSourceLocation(prefabs[0].file, prefabs[0].line, "prefab_outlet")
                )
                return
            }

            val step = object : BaseListPopupStep<PrefabClassLinkData>("Navigate to Unity Prefab", prefabs) {
                override fun getTextFor(value: PrefabClassLinkData): String {
                    val suffix = if (value.outletCount > 0) " (${value.outletCount} outlets)" else ""
                    return "${value.prefabName}.prefab$suffix  —  ${value.file}"
                }

                override fun getIconFor(value: PrefabClassLinkData): Icon = LuaIcons.UNITY_PREFAB

                override fun isSpeedSearchEnabled(): Boolean = true

                override fun onChosen(selectedValue: PrefabClassLinkData, finalChoice: Boolean): PopupStep<*>? {
                    return doFinalStep {
                        openLocation(
                            project,
                            sourceIndex,
                            IndexedSourceLocation(selectedValue.file, selectedValue.line, "prefab_outlet")
                        )
                    }
                }
            }
            val popup = JBPopupFactory.getInstance().createListPopup(step)
            if (mouseEvent != null && mouseEvent.component != null && mouseEvent.component.isShowing) {
                popup.show(RelativePoint(mouseEvent))
            } else {
                popup.showCenteredInCurrentWindow(project)
            }
        }

        fun openLocation(
            project: Project,
            sourceIndex: LuaSourceIndexService,
            loc: IndexedSourceLocation
        ) {
            val elem = sourceIndex.resolveToPsiElement(loc)
            val vFile = elem?.containingFile?.virtualFile ?: return
            OpenFileDescriptor(project, vFile, (loc.line - 1).coerceAtLeast(0), 0).navigate(true)
        }
    }
}
