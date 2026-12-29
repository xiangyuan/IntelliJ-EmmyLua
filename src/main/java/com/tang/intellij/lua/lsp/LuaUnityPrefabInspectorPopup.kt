package com.tang.intellij.lua.lsp

import com.intellij.icons.AllIcons
import com.intellij.ide.actions.RevealFileAction
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.command.WriteCommandAction
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.ide.CopyPasteManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.ComboBox
import com.intellij.openapi.ui.popup.JBPopup
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.util.SystemInfo
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.psi.PsiElement
import com.intellij.psi.impl.FakePsiElement
import com.intellij.ui.ColoredTableCellRenderer
import com.intellij.ui.ColoredTreeCellRenderer
import com.intellij.ui.JBColor
import com.intellij.ui.SearchTextField
import com.intellij.ui.SimpleTextAttributes
import com.intellij.ui.awt.RelativePoint
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTabbedPane
import com.intellij.ui.table.JBTable
import com.intellij.ui.treeStructure.Tree
import com.intellij.util.ui.JBUI
import com.intellij.util.ui.UIUtil
import com.tang.intellij.lua.lang.LuaIcons
import java.awt.BorderLayout
import java.awt.Dimension
import java.awt.FlowLayout
import java.awt.datatransfer.StringSelection
import java.awt.event.KeyAdapter
import java.awt.event.KeyEvent
import java.awt.event.MouseAdapter
import java.awt.event.MouseEvent
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import javax.swing.Box
import javax.swing.BoxLayout
import javax.swing.Icon
import javax.swing.JButton
import javax.swing.JPanel
import javax.swing.JTable
import javax.swing.JTree
import javax.swing.ListSelectionModel
import javax.swing.event.DocumentEvent
import javax.swing.event.DocumentListener
import javax.swing.table.AbstractTableModel
import javax.swing.tree.DefaultMutableTreeNode
import javax.swing.tree.DefaultTreeModel
import javax.swing.tree.TreePath

/**
 * Live parsed snapshot of a single Unity `.prefab` file for the Interactive Prefab Inspector.
 */
data class ParsedPrefabOutlet(
    val name: String,
    val componentType: String,
    val hierarchyPath: String,
    val isActive: Boolean,
    val textPreview: String,
    val yamlLine: Int,
    val targetGoId: String?
)

data class ParsedPrefabNode(
    val goId: String,
    val name: String,
    val hierarchyPath: String,
    val isActive: Boolean,
    val components: List<String>,
    val textPreview: String,
    val boundOutlets: List<String>,
    val yamlLine: Int,
    val children: MutableList<ParsedPrefabNode> = mutableListOf()
)

data class ParsedPrefabSnapshot(
    val prefabName: String,
    val nioPath: Path?,
    val assetDisplayPath: String,
    val controllerType: String?,
    val bindingLine: Int,
    val outlets: List<ParsedPrefabOutlet>,
    val roots: List<ParsedPrefabNode>,
    val totalNodes: Int
)

/**
 * Interactive Unity Prefab Inspector Popup — replaces dumping raw unreadable YAML in the Lua IDE!
 *
 * Features:
 * - **100% of `LuaOutlet` fields** (zero truncation) in a searchable table showing:
 *   field name, Unity component type, exact Prefab Hierarchy path, active/inactive badge,
 *   default text preview, and live usage count inside the current `.lua` file.
 * - **Visual Unity-style UI Hierarchy Tree** preserving exact `m_Children` order, dimmed inactive
 *   GameObjects (`m_IsActive: 0`), attached components, and highlighted `-> self.<Outlet>` tags.
 * - **Direct IDE actions**: Insert `self.<Field>`, Locate node in Hierarchy, Jump to Lua usages,
 *   Jump to C# component source (`CustomText.cs` / `Slider`), Copy Hierarchy/Asset path,
 *   Reveal in Finder/Explorer, Clean redundant `---@field` annotations, and optional Raw YAML view.
 */
object LuaUnityPrefabInspectorPopup {

    fun show(
        project: Project,
        className: String,
        prefabs: List<PrefabClassLinkData>,
        initialFocusOutlet: String? = null,
        mouseEvent: MouseEvent? = null
    ) {
        if (project.isDisposed || prefabs.isEmpty()) return

        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val activeEditor = FileEditorManager.getInstance(project).selectedTextEditor
        val luaText = activeEditor?.document?.text.orEmpty()

        val snapshots = prefabs.map { link -> parsePrefabLive(sourceIndex, link) }
        var currentSnap = if (!initialFocusOutlet.isNullOrBlank()) {
            snapshots.firstOrNull { s -> s.outlets.any { it.name == initialFocusOutlet } } ?: snapshots[0]
        } else {
            snapshots[0]
        }

        // Compute `self.<Outlet>` usage lines in the currently open Lua file
        fun computeLuaUsageLines(text: String, outlets: List<ParsedPrefabOutlet>): Map<String, List<Int>> {
            if (text.isEmpty() || outlets.isEmpty()) return emptyMap()
            val result = HashMap<String, MutableList<Int>>()
            val wanted = outlets.map { it.name }.toSet()
            val pattern = Regex("""\bself\.([A-Za-z_][A-Za-z0-9_]*)\b""")
            text.lines().forEachIndexed { lineIdx, line ->
                for (m in pattern.findAll(line)) {
                    val name = m.groupValues[1]
                    if (name in wanted) {
                        result.getOrPut(name) { mutableListOf() }.add(lineIdx + 1)
                    }
                }
            }
            return result
        }

        var usageLinesMap = computeLuaUsageLines(luaText, currentSnap.outlets)
        var popupRef: JBPopup? = null

        val rootPanel = JPanel(BorderLayout(0, JBUI.scale(6)))
        rootPanel.border = JBUI.Borders.empty(10, 12, 10, 12)
        rootPanel.preferredSize = Dimension(JBUI.scale(780), JBUI.scale(520))

        // --- Top Bar: Prefab header + optional multi-prefab selector + Search box ---
        val topPanel = JPanel()
        topPanel.layout = BoxLayout(topPanel, BoxLayout.Y_AXIS)

        val headerRow = JPanel(BorderLayout(JBUI.scale(8), 0))
        val titleLabel = JBLabel("", LuaIcons.UNITY_PREFAB, JBLabel.LEFT)
        val pathLabel = JBLabel()
        pathLabel.foreground = UIUtil.getContextHelpForeground()
        pathLabel.font = JBUI.Fonts.smallFont()

        val titleStack = JPanel()
        titleStack.layout = BoxLayout(titleStack, BoxLayout.Y_AXIS)
        titleStack.add(titleLabel)
        titleStack.add(Box.createVerticalStrut(JBUI.scale(2)))
        titleStack.add(pathLabel)
        headerRow.add(titleStack, BorderLayout.CENTER)

        val prefabCombo: ComboBox<String>? = if (snapshots.size > 1) {
            ComboBox(snapshots.map { "${it.prefabName}.prefab (${it.outlets.size} outlets)" }.toTypedArray()).also { cb ->
                cb.selectedIndex = snapshots.indexOf(currentSnap).coerceAtLeast(0)
                headerRow.add(cb, BorderLayout.EAST)
            }
        } else {
            null
        }
        topPanel.add(headerRow)
        topPanel.add(Box.createVerticalStrut(JBUI.scale(8)))

        val searchField = SearchTextField(false)
        searchField.textEditor.emptyText.text = "Filter outlets, component types, hierarchy paths, or text..."
        topPanel.add(searchField)
        rootPanel.add(topPanel, BorderLayout.NORTH)

        // --- Center Tabs: Tab 1 (LuaOutlets Table) & Tab 2 (Unity Hierarchy Tree) ---
        val tabbedPane = JBTabbedPane()

        // Tab 1: LuaOutlets Table
        val tableModel = OutletTableModel()
        val outletTable = JBTable(tableModel)
        outletTable.setSelectionMode(ListSelectionModel.SINGLE_SELECTION)
        outletTable.setShowGrid(false)
        outletTable.rowHeight = JBUI.scale(24)
        outletTable.intercellSpacing = Dimension(0, 0)
        outletTable.tableHeader.reorderingAllowed = false
        outletTable.setDefaultRenderer(Object::class.java, OutletCellRenderer { usageLinesMap })

        val outletsTabPanel = JPanel(BorderLayout(0, JBUI.scale(6)))
        outletsTabPanel.add(JBScrollPane(outletTable), BorderLayout.CENTER)

        val outletActionBar = JPanel(FlowLayout(FlowLayout.LEFT, JBUI.scale(6), 0))
        val btnInsertOutlet = JButton("Insert self.<Field>", AllIcons.Actions.Edit)
        val btnLocateTree = JButton("Locate in Hierarchy", AllIcons.General.Locate)
        val btnGotoType = JButton("Go to C# Type", LuaIcons.CSHARP)
        val btnGotoUsage = JButton("Jump to Lua Usage", AllIcons.Actions.Find)
        outletActionBar.add(btnInsertOutlet)
        outletActionBar.add(btnLocateTree)
        outletActionBar.add(btnGotoType)
        outletActionBar.add(btnGotoUsage)
        outletsTabPanel.add(outletActionBar, BorderLayout.SOUTH)

        // Tab 2: Visual Unity Hierarchy Tree
        val treeRoot = DefaultMutableTreeNode("Root")
        val treeModel = DefaultTreeModel(treeRoot)
        val hierarchyTree = Tree(treeModel)
        hierarchyTree.isRootVisible = false
        hierarchyTree.showsRootHandles = true
        hierarchyTree.cellRenderer = PrefabHierarchyCellRenderer()

        val hierarchyTabPanel = JPanel(BorderLayout(0, JBUI.scale(6)))
        hierarchyTabPanel.add(JBScrollPane(hierarchyTree), BorderLayout.CENTER)

        val nodeInfoBar = JPanel(BorderLayout(JBUI.scale(8), 0))
        val nodeDetailLabel = JBLabel("Select a GameObject to inspect components & path")
        nodeDetailLabel.foreground = UIUtil.getContextHelpForeground()
        nodeDetailLabel.font = JBUI.Fonts.smallFont()
        val nodeActions = JPanel(FlowLayout(FlowLayout.RIGHT, JBUI.scale(6), 0))
        val btnCopyNodePath = JButton("Copy Path", AllIcons.Actions.Copy)
        val btnInsertNodeOutlet = JButton("Insert self.<Outlet>", AllIcons.Actions.Edit)
        nodeActions.add(btnInsertNodeOutlet)
        nodeActions.add(btnCopyNodePath)
        nodeInfoBar.add(nodeDetailLabel, BorderLayout.CENTER)
        nodeInfoBar.add(nodeActions, BorderLayout.EAST)
        hierarchyTabPanel.add(nodeInfoBar, BorderLayout.SOUTH)

        tabbedPane.addTab("LuaOutlets", LuaIcons.CLASS_FIELD, outletsTabPanel)
        tabbedPane.addTab("UI Hierarchy", LuaIcons.UNITY_PREFAB, hierarchyTabPanel)
        rootPanel.add(tabbedPane, BorderLayout.CENTER)

        // --- Bottom Footer Bar ---
        val footerPanel = JPanel(BorderLayout())
        val footerLeft = JPanel(FlowLayout(FlowLayout.LEFT, JBUI.scale(6), 0))
        val revealLabel = if (SystemInfo.isMac) "Reveal in Finder" else "Show in Explorer"
        val btnReveal = JButton(revealLabel, AllIcons.Nodes.Folder)
        val btnCopyAsset = JButton("Copy Asset Path", AllIcons.Actions.Copy)
        val btnCleanFields = JButton("Clean Redundant @field", AllIcons.Actions.GC)
        footerLeft.add(btnReveal)
        footerLeft.add(btnCopyAsset)
        footerLeft.add(btnCleanFields)

        val footerRight = JPanel(FlowLayout(FlowLayout.RIGHT, JBUI.scale(6), 0))
        val btnOpenYaml = JButton("Open Raw YAML", AllIcons.FileTypes.Yaml)
        footerRight.add(btnOpenYaml)

        footerPanel.add(footerLeft, BorderLayout.WEST)
        footerPanel.add(footerRight, BorderLayout.EAST)
        rootPanel.add(footerPanel, BorderLayout.SOUTH)

        // --- Helper Functions ---
        fun selectedOutlet(): ParsedPrefabOutlet? {
            val row = outletTable.selectedRow
            return if (row in 0 until tableModel.rowCount) tableModel.getRow(row) else null
        }

        fun selectedHierarchyNode(): ParsedPrefabNode? {
            val node = hierarchyTree.lastSelectedPathComponent as? DefaultMutableTreeNode ?: return null
            return node.userObject as? ParsedPrefabNode
        }

        fun updateOutletButtons() {
            val sel = selectedOutlet()
            btnInsertOutlet.isEnabled = sel != null && activeEditor != null && !activeEditor.isDisposed
            btnInsertOutlet.text = if (sel != null) "Insert self.${sel.name}" else "Insert self.<Field>"
            btnLocateTree.isEnabled = sel != null && currentSnap.totalNodes > 0 && !sel.targetGoId.isNullOrBlank()
            btnGotoType.isEnabled = sel != null && sel.componentType.isNotBlank()
            val uses = sel?.let { usageLinesMap[it.name].orEmpty() }.orEmpty()
            btnGotoUsage.isEnabled = uses.isNotEmpty() && activeEditor != null
            btnGotoUsage.text = if (uses.isNotEmpty()) "Jump to Lua Usage (${uses.size})" else "Unused in Lua"
        }

        fun updateHierarchyButtons() {
            val node = selectedHierarchyNode()
            if (node == null) {
                nodeDetailLabel.text = "Select a GameObject to inspect components & path"
                btnCopyNodePath.isEnabled = false
                btnInsertNodeOutlet.isEnabled = false
                return
            }
            val activeTag = if (node.isActive) "" else " [Inactive]"
            val comps = if (node.components.isNotEmpty()) {
                " — " + node.components.joinToString(", ") { it.substringAfterLast('.') }
            } else {
                ""
            }
            nodeDetailLabel.text = "${node.hierarchyPath}$activeTag$comps"
            btnCopyNodePath.isEnabled = node.hierarchyPath.isNotBlank()
            val primaryOutlet = node.boundOutlets.firstOrNull()
            btnInsertNodeOutlet.isEnabled = primaryOutlet != null && activeEditor != null && !activeEditor.isDisposed
            btnInsertNodeOutlet.text = if (primaryOutlet != null) "Insert self.$primaryOutlet" else "Insert self.<Outlet>"
        }

        fun rebuildTree(filter: String) {
            treeRoot.removeAllChildren()
            val q = filter.trim().lowercase()
            for (r in currentSnap.roots) {
                buildFilteredTreeNode(r, q)?.let { treeRoot.add(it) }
            }
            treeModel.reload()
            // Expand top 3 levels (or all when filtering) so the UI layout is immediately scannable
            val maxDepth = if (q.isNotEmpty()) 12 else 3
            expandTreeToDepth(hierarchyTree, TreePath(treeRoot), 0, maxDepth)
            updateHierarchyButtons()
        }

        fun applyFilter() {
            val q = searchField.text.trim().lowercase()
            val filtered = if (q.isEmpty()) {
                currentSnap.outlets
            } else {
                currentSnap.outlets.filter { o ->
                    o.name.lowercase().contains(q) ||
                        o.componentType.lowercase().contains(q) ||
                        o.hierarchyPath.lowercase().contains(q) ||
                        o.textPreview.lowercase().contains(q)
                }
            }
            tableModel.setRows(filtered)
            if (filtered.isNotEmpty()) {
                outletTable.setRowSelectionInterval(0, 0)
            }
            updateOutletButtons()
            rebuildTree(q)
        }

        fun loadSnapshot(snap: ParsedPrefabSnapshot, focusOutlet: String?) {
            currentSnap = snap
            usageLinesMap = computeLuaUsageLines(luaText, snap.outlets)

            val ctrlSuffix = snap.controllerType?.substringAfterLast('.')?.let { " ($it)" }.orEmpty()
            titleLabel.text = "<html><b>${escapeHtml(className)}</b> ⇄ <b>${escapeHtml(snap.prefabName)}.prefab</b>$ctrlSuffix</html>"
            pathLabel.text = snap.assetDisplayPath

            tabbedPane.setTitleAt(0, "LuaOutlets (${snap.outlets.size})")
            tabbedPane.setTitleAt(1, "UI Hierarchy (${snap.totalNodes})")

            btnReveal.isEnabled = snap.nioPath != null && Files.exists(snap.nioPath)
            btnOpenYaml.isEnabled = snap.nioPath != null && Files.exists(snap.nioPath)

            val autoNames = snap.outlets.map { it.name }.toSet()
            val redundantCount = if (activeEditor != null && !activeEditor.isDisposed) {
                CleanRedundantOutletAnnotationsIntention.findRedundantOutletLineNumbers(activeEditor.document.text, autoNames).size
            } else {
                0
            }
            btnCleanFields.isVisible = redundantCount > 0
            btnCleanFields.text = "Clean Redundant @field ($redundantCount)"

            applyFilter()

            if (!focusOutlet.isNullOrBlank()) {
                val idx = tableModel.indexOfOutlet(focusOutlet)
                if (idx >= 0) {
                    outletTable.setRowSelectionInterval(idx, idx)
                    outletTable.scrollRectToVisible(outletTable.getCellRect(idx, 0, true))
                    updateOutletButtons()
                }
            } else if (snap.outlets.isEmpty() && snap.totalNodes > 0) {
                tabbedPane.selectedIndex = 1
            }

            // Column proportions
            val cm = outletTable.columnModel
            if (cm.columnCount >= 4) {
                cm.getColumn(0).preferredWidth = JBUI.scale(175)
                cm.getColumn(1).preferredWidth = JBUI.scale(165)
                cm.getColumn(2).preferredWidth = JBUI.scale(335)
                cm.getColumn(3).preferredWidth = JBUI.scale(75)
            }
        }

        fun insertSelfField(fieldName: String) {
            val ed = activeEditor ?: return
            if (ed.isDisposed || project.isDisposed) return
            popupRef?.cancel()
            WriteCommandAction.runWriteCommandAction(project, "Insert self.$fieldName", null, {
                val caretOffset = ed.caretModel.offset.coerceIn(0, ed.document.textLength)
                val snippet = "self.$fieldName"
                ed.document.insertString(caretOffset, snippet)
                ed.caretModel.moveToOffset(caretOffset + snippet.length)
            })
        }

        fun navigateToCSharpType(componentType: String) {
            if (componentType.isBlank() || project.isDisposed) return
            popupRef?.cancel()
            val candidates = linkedSetOf(componentType)
            if (componentType.startsWith("CS.")) {
                candidates.add(componentType.removePrefix("CS."))
            } else {
                candidates.add("CS.$componentType")
            }
            for (key in candidates) {
                val loc = sourceIndex.resolveSymbol(key)
                if (loc != null) {
                    LuaUnityGutterLineMarkerProvider.openLocation(project, sourceIndex, loc)
                    return
                }
            }
            // Fallback to LSP workspace/symbol (e.g. DLL-only `CS.UnityEngine.UI.Slider`)
            ApplicationManager.getApplication().executeOnPooledThread {
                val bridge = LuaLspLifecycleBridge.instance
                for (key in candidates) {
                    val targets = bridge.resolveWorkspaceSymbolViaLsp(project, key)
                    val first = targets.firstOrNull() ?: continue
                    ApplicationManager.getApplication().invokeLater {
                        if (!project.isDisposed) {
                            OpenFileDescriptor(project, first.file, first.zeroBasedLine, first.zeroBasedCharacter)
                                .navigate(true)
                        }
                    }
                    return@executeOnPooledThread
                }
            }
        }

        fun locateGoInHierarchy(goId: String?) {
            if (goId.isNullOrBlank()) return
            if (searchField.text.isNotEmpty()) {
                searchField.text = ""
            }
            tabbedPane.selectedIndex = 1
            val foundPath = findTreePathByGoId(treeRoot, goId) ?: return
            hierarchyTree.expandPath(foundPath.parentPath)
            hierarchyTree.selectionPath = foundPath
            hierarchyTree.scrollPathToVisible(foundPath)
            updateHierarchyButtons()
        }

        // --- Event Listeners ---
        prefabCombo?.addActionListener {
            val idx = prefabCombo.selectedIndex
            if (idx in snapshots.indices) {
                loadSnapshot(snapshots[idx], null)
            }
        }

        searchField.addDocumentListener(object : DocumentListener {
            override fun insertUpdate(e: DocumentEvent?) = applyFilter()
            override fun removeUpdate(e: DocumentEvent?) = applyFilter()
            override fun changedUpdate(e: DocumentEvent?) = applyFilter()
        })

        outletTable.selectionModel.addListSelectionListener { updateOutletButtons() }
        outletTable.addMouseListener(object : MouseAdapter() {
            override fun mouseClicked(e: MouseEvent) {
                if (e.clickCount == 2) {
                    val sel = selectedOutlet() ?: return
                    if (e.isMetaDown || e.isControlDown) {
                        navigateToCSharpType(sel.componentType)
                    } else if (!sel.targetGoId.isNullOrBlank() && !initialFocusOutlet.isNullOrBlank()) {
                        locateGoInHierarchy(sel.targetGoId)
                    } else {
                        insertSelfField(sel.name)
                    }
                }
            }
        })
        outletTable.addKeyListener(object : KeyAdapter() {
            override fun keyPressed(e: KeyEvent) {
                if (e.keyCode == KeyEvent.VK_ENTER) {
                    e.consume()
                    selectedOutlet()?.let { insertSelfField(it.name) }
                }
            }
        })

        hierarchyTree.addTreeSelectionListener { updateHierarchyButtons() }
        hierarchyTree.addMouseListener(object : MouseAdapter() {
            override fun mouseClicked(e: MouseEvent) {
                if (e.clickCount == 2) {
                    val node = selectedHierarchyNode() ?: return
                    val outlet = node.boundOutlets.firstOrNull()
                    if (outlet != null) {
                        insertSelfField(outlet)
                    } else if (node.hierarchyPath.isNotBlank()) {
                        copyTextToClipboard(node.hierarchyPath)
                        nodeDetailLabel.text = "Copied path: ${node.hierarchyPath}"
                    }
                }
            }
        })

        btnInsertOutlet.addActionListener {
            selectedOutlet()?.let { insertSelfField(it.name) }
        }
        btnLocateTree.addActionListener {
            selectedOutlet()?.let { locateGoInHierarchy(it.targetGoId) }
        }
        btnGotoType.addActionListener {
            selectedOutlet()?.let { navigateToCSharpType(it.componentType) }
        }
        btnGotoUsage.addActionListener {
            val sel = selectedOutlet() ?: return@addActionListener
            val ed = activeEditor ?: return@addActionListener
            val lines = usageLinesMap[sel.name].orEmpty()
            if (lines.isEmpty() || ed.isDisposed) return@addActionListener
            val curLine1 = ed.document.getLineNumber(ed.caretModel.offset.coerceIn(0, ed.document.textLength)) + 1
            val nextLine1 = lines.firstOrNull { it > curLine1 } ?: lines.first()
            val vf = FileDocumentManager.getInstance().getFile(ed.document) ?: return@addActionListener
            popupRef?.cancel()
            OpenFileDescriptor(project, vf, (nextLine1 - 1).coerceAtLeast(0), 0).navigate(true)
        }

        btnCopyNodePath.addActionListener {
            val node = selectedHierarchyNode() ?: return@addActionListener
            val relPath = node.hierarchyPath.substringAfter('/', node.hierarchyPath)
            copyTextToClipboard(relPath)
            nodeDetailLabel.text = "Copied: \"$relPath\""
        }
        btnInsertNodeOutlet.addActionListener {
            val outlet = selectedHierarchyNode()?.boundOutlets?.firstOrNull() ?: return@addActionListener
            insertSelfField(outlet)
        }

        btnReveal.addActionListener {
            val nio = currentSnap.nioPath ?: return@addActionListener
            popupRef?.cancel()
            if (Files.exists(nio)) {
                RevealFileAction.openFile(nio)
            }
        }
        btnCopyAsset.addActionListener {
            copyTextToClipboard(currentSnap.assetDisplayPath)
            pathLabel.text = "Copied: ${currentSnap.assetDisplayPath}"
        }
        btnCleanFields.addActionListener {
            val ed = activeEditor ?: return@addActionListener
            if (ed.isDisposed || project.isDisposed) return@addActionListener
            val autoNames = currentSnap.outlets.map { it.name }.toSet()
            val lines = CleanRedundantOutletAnnotationsIntention.findRedundantOutletLineNumbers(ed.document.text, autoNames)
            if (lines.isEmpty()) return@addActionListener
            popupRef?.cancel()
            WriteCommandAction.runWriteCommandAction(project, "Clean redundant LuaOutlet ---@field annotations", null, {
                val doc = ed.document
                for (ln in lines.asReversed()) {
                    if (ln < 0 || ln >= doc.lineCount) continue
                    val start = doc.getLineStartOffset(ln)
                    val end = if (ln + 1 < doc.lineCount) doc.getLineStartOffset(ln + 1) else doc.getLineEndOffset(ln)
                    doc.deleteString(start, end)
                }
            })
        }
        btnOpenYaml.addActionListener {
            val nio = currentSnap.nioPath ?: return@addActionListener
            val targetLine = selectedOutlet()?.yamlLine
                ?: selectedHierarchyNode()?.yamlLine
                ?: currentSnap.bindingLine
            popupRef?.cancel()
            ApplicationManager.getApplication().executeOnPooledThread {
                val vf = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(nio) ?: return@executeOnPooledThread
                ApplicationManager.getApplication().invokeLater {
                    if (!project.isDisposed) {
                        OpenFileDescriptor(project, vf, (targetLine - 1).coerceAtLeast(0), 0).navigate(true)
                    }
                }
            }
        }

        loadSnapshot(currentSnap, initialFocusOutlet)

        val popup = JBPopupFactory.getInstance()
            .createComponentPopupBuilder(rootPanel, searchField.textEditor)
            .setTitle("Unity Prefab Inspector — $className")
            .setMovable(true)
            .setResizable(true)
            .setRequestFocus(true)
            .setCancelOnClickOutside(true)
            .setCancelKeyEnabled(true)
            .createPopup()
        popupRef = popup

        if (mouseEvent != null && mouseEvent.component != null && mouseEvent.component.isShowing) {
            popup.show(RelativePoint(mouseEvent))
        } else if (activeEditor != null && !activeEditor.isDisposed) {
            popup.showInBestPositionFor(activeEditor)
        } else {
            popup.showCenteredInCurrentWindow(project)
        }
    }

    private fun copyTextToClipboard(text: String) {
        CopyPasteManager.getInstance().setContents(StringSelection(text))
    }

    private fun escapeHtml(s: String): String =
        s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")

    private fun buildFilteredTreeNode(node: ParsedPrefabNode, query: String): DefaultMutableTreeNode? {
        val childTreeNodes = mutableListOf<DefaultMutableTreeNode>()
        for (child in node.children) {
            buildFilteredTreeNode(child, query)?.let { childTreeNodes.add(it) }
        }
        val selfMatches = query.isEmpty() ||
            node.name.lowercase().contains(query) ||
            node.hierarchyPath.lowercase().contains(query) ||
            node.boundOutlets.any { it.lowercase().contains(query) } ||
            node.components.any { it.lowercase().contains(query) } ||
            node.textPreview.lowercase().contains(query)

        if (!selfMatches && childTreeNodes.isEmpty()) return null
        val tn = DefaultMutableTreeNode(node)
        for (c in childTreeNodes) tn.add(c)
        return tn
    }

    private fun expandTreeToDepth(tree: JTree, path: TreePath, depth: Int, maxDepth: Int) {
        if (depth > maxDepth) return
        val node = path.lastPathComponent as? DefaultMutableTreeNode ?: return
        tree.expandPath(path)
        for (i in 0 until node.childCount) {
            val child = node.getChildAt(i)
            expandTreeToDepth(tree, path.pathByAddingChild(child), depth + 1, maxDepth)
        }
    }

    private fun findTreePathByGoId(root: DefaultMutableTreeNode, goId: String): TreePath? {
        val obj = root.userObject as? ParsedPrefabNode
        if (obj != null && obj.goId == goId) {
            return TreePath(root.path)
        }
        for (i in 0 until root.childCount) {
            val child = root.getChildAt(i) as? DefaultMutableTreeNode ?: continue
            findTreePathByGoId(child, goId)?.let { return it }
        }
        return null
    }

    // -------------------------------------------------------------------------
    // Live Unity `.prefab` YAML Parser (< 5ms per Prefab, zero index bloat!)
    // -------------------------------------------------------------------------

    private data class RawGo(
        var name: String = "",
        var isActive: Boolean = true,
        val line: Int = 1,
        val compIds: MutableList<String> = mutableListOf()
    )

    private data class RawTransform(
        var goId: String = "",
        var fatherId: String? = null,
        val childTfIds: MutableList<String> = mutableListOf(),
        val isRect: Boolean = false
    )

    private data class RawOutlet(
        val name: String,
        var componentType: String = "",
        var targetFileId: String = "",
        val line: Int = 1
    )

    fun parsePrefabLive(
        sourceIndex: LuaSourceIndexService,
        link: PrefabClassLinkData
    ): ParsedPrefabSnapshot {
        val nioPath = sourceIndex.resolveNioPath(link.file)
        val displayPath = formatAssetDisplayPath(link.file, nioPath)

        val content = if (nioPath != null && Files.isRegularFile(nioPath)) {
            try {
                Files.readString(nioPath, StandardCharsets.UTF_8)
            } catch (_: Throwable) {
                null
            }
        } else {
            null
        }

        if (content.isNullOrEmpty()) {
            val fallbackOutlets = link.outlets.map {
                ParsedPrefabOutlet(
                    name = it.name,
                    componentType = it.componentType,
                    hierarchyPath = "",
                    isActive = true,
                    textPreview = "",
                    yamlLine = link.line,
                    targetGoId = null
                )
            }
            return ParsedPrefabSnapshot(
                prefabName = link.prefabName,
                nioPath = nioPath,
                assetDisplayPath = displayPath,
                controllerType = link.controllerType,
                bindingLine = link.line,
                outlets = fallbackOutlets,
                roots = emptyList(),
                totalNodes = 0
            )
        }

        val gos = LinkedHashMap<String, RawGo>()
        val transforms = LinkedHashMap<String, RawTransform>()
        val compToGo = HashMap<String, String>()
        val compTypes = HashMap<String, String>()
        val compText = HashMap<String, String>()
        val rawOutlets = mutableListOf<RawOutlet>()

        var curClassId = 0
        var curFileId = ""
        var inChildren = false
        var inOutlets = false
        var curOutlet: RawOutlet? = null

        val lines = content.lines()
        for (i in lines.indices) {
            val rawLine = lines[i]
            val lineNo = i + 1
            val trimmed = rawLine.trim()

            if (trimmed.startsWith("--- !u!")) {
                if (curOutlet != null) {
                    rawOutlets.add(curOutlet)
                    curOutlet = null
                }
                inChildren = false
                inOutlets = false
                val rest = trimmed.removePrefix("--- !u!").trim()
                val parts = rest.split(Regex("\\s+"))
                curClassId = parts.getOrNull(0)?.toIntOrNull() ?: 0
                curFileId = parts.getOrNull(1)?.trimStart('&').orEmpty()
                when (curClassId) {
                    1 -> gos[curFileId] = RawGo(line = lineNo)
                    4, 224 -> {
                        transforms[curFileId] = RawTransform(isRect = curClassId == 224)
                        compTypes[curFileId] = if (curClassId == 224) "RectTransform" else "Transform"
                    }
                    else -> builtinUnityClassName(curClassId)?.let { compTypes[curFileId] = it }
                }
                continue
            }

            if (curFileId.isEmpty()) continue

            when (curClassId) {
                1 -> {
                    val go = gos[curFileId] ?: continue
                    when {
                        trimmed.startsWith("m_Name:") ->
                            go.name = trimmed.substringAfter(':').trim().trim('"', '\'')
                        trimmed.startsWith("m_IsActive:") ->
                            go.isActive = trimmed.substringAfter(':').trim() != "0"
                        trimmed.startsWith("- component:") ->
                            extractFileId(trimmed)?.let { go.compIds.add(it) }
                    }
                }
                4, 224 -> {
                    val tf = transforms[curFileId] ?: continue
                    if (inChildren) {
                        if (trimmed.startsWith("- {fileID:") || trimmed.startsWith("-{fileID:")) {
                            extractFileId(trimmed)?.let { tf.childTfIds.add(it) }
                            continue
                        } else {
                            inChildren = false
                        }
                    }
                    when {
                        trimmed.startsWith("m_GameObject:") -> {
                            extractFileId(trimmed)?.let { gid ->
                                tf.goId = gid
                                compToGo[curFileId] = gid
                            }
                        }
                        trimmed.startsWith("m_Children:") -> {
                            inChildren = !trimmed.endsWith("[]")
                        }
                        trimmed.startsWith("m_Father:") -> {
                            extractFileId(trimmed)?.takeIf { it != "0" }?.let { tf.fatherId = it }
                        }
                    }
                }
                else -> {
                    if (trimmed.startsWith("m_GameObject:")) {
                        extractFileId(trimmed)?.let { compToGo[curFileId] = it }
                    } else if (trimmed.startsWith("m_Text:") || trimmed.startsWith("m_text:")) {
                        val txt = trimmed.substringAfter(':').trim().trim('"', '\'')
                        if (txt.isNotEmpty() && txt != "{}") {
                            compText[curFileId] = decodeSimpleUnityUnicode(txt)
                        }
                    }
                    if (curClassId == 114) {
                        if (inOutlets) {
                            when {
                                trimmed.startsWith("- Name:") || trimmed.startsWith("- name:") -> {
                                    curOutlet?.let { rawOutlets.add(it) }
                                    curOutlet = RawOutlet(
                                        name = trimmed.substringAfter(':').trim().trim('"', '\''),
                                        line = lineNo
                                    )
                                    continue
                                }
                                curOutlet != null && (trimmed.startsWith("ComponentType:") || trimmed.startsWith("componentType:")) -> {
                                    curOutlet.componentType = trimmed.substringAfter(':').trim().trim('"', '\'')
                                    continue
                                }
                                curOutlet != null && (trimmed.startsWith("TargetObject:") || trimmed.startsWith("Object:") || trimmed.startsWith("object:")) -> {
                                    extractFileId(trimmed)?.let { curOutlet.targetFileId = it }
                                    continue
                                }
                                rawLine.isNotEmpty() && !rawLine[0].isWhitespace() && !rawLine.startsWith("-") -> {
                                    curOutlet?.let { rawOutlets.add(it) }
                                    curOutlet = null
                                    inOutlets = false
                                }
                            }
                        }
                        when {
                            trimmed.startsWith("outletInfos:") -> {
                                inOutlets = !trimmed.endsWith("[]")
                                compTypes[curFileId] = "LuaOutlet"
                            }
                            trimmed.startsWith("UILuaPath:") || trimmed.startsWith("LuaPath:") ->
                                compTypes[curFileId] = link.controllerType?.substringAfterLast('.') ?: "UILuaController"
                            trimmed.startsWith("m_OnClick:") -> compTypes[curFileId] = "Button"
                            trimmed.startsWith("m_Sprite:") -> compTypes.putIfAbsent(curFileId, "Image")
                            trimmed.startsWith("m_FontData:") -> compTypes[curFileId] = "Text"
                            trimmed.startsWith("m_fontAsset:") -> compTypes[curFileId] = "TMP_Text"
                            trimmed.startsWith("m_MaxValue:") -> compTypes[curFileId] = "Slider"
                            trimmed.startsWith("m_IsOn:") -> compTypes[curFileId] = "Toggle"
                            trimmed.startsWith("m_Content:") -> compTypes[curFileId] = "ScrollRect"
                        }
                    }
                }
            }
        }
        curOutlet?.let { rawOutlets.add(it) }

        val goToTf = HashMap<String, String>()
        for ((tfId, tf) in transforms) {
            if (tf.goId.isNotEmpty()) goToTf[tf.goId] = tfId
        }

        fun buildGoPath(goId: String): String {
            var tfId = goToTf[goId]
            val parts = ArrayList<String>()
            val visited = HashSet<String>()
            while (tfId != null && visited.add(tfId)) {
                val tf = transforms[tfId] ?: break
                val g = gos[tf.goId]
                if (g != null && g.name.isNotEmpty()) parts.add(g.name)
                tfId = tf.fatherId
            }
            parts.reverse()
            return parts.joinToString("/")
        }

        // Map outlets -> GameObject IDs
        val goBoundOutlets = HashMap<String, MutableList<String>>()
        val goOutletCompTypes = HashMap<String, MutableList<String>>()
        val resolvedOutlets = LinkedHashMap<String, ParsedPrefabOutlet>()

        for (o in rawOutlets) {
            if (o.name.isBlank()) continue
            val tid = o.targetFileId
            val gid = when {
                tid.isEmpty() || tid == "0" -> null
                tid in gos -> tid
                else -> compToGo[tid]
            }
            val path = gid?.let { buildGoPath(it) }.orEmpty()
            val active = gid?.let { gos[it]?.isActive } ?: true
            val txt = compText[tid].orEmpty().ifEmpty {
                gid?.let { g -> gos[g]?.compIds?.firstNotNullOfOrNull { compText[it] } }.orEmpty()
            }
            if (gid != null) {
                goBoundOutlets.getOrPut(gid) { mutableListOf() }.add(o.name)
                if (o.componentType.isNotBlank()) {
                    goOutletCompTypes.getOrPut(gid) { mutableListOf() }.add(o.componentType.substringAfterLast('.'))
                }
            }
            resolvedOutlets[o.name] = ParsedPrefabOutlet(
                name = o.name,
                componentType = o.componentType.ifBlank { "UnityEngine.GameObject" },
                hierarchyPath = path,
                isActive = active,
                textPreview = txt,
                yamlLine = o.line,
                targetGoId = gid
            )
        }

        // Merge any inherited Prefab Variant outlets from `source_index.json` that weren't directly in this file
        for (indexed in link.outlets) {
            if (indexed.name.isNotBlank() && indexed.name !in resolvedOutlets) {
                resolvedOutlets[indexed.name] = ParsedPrefabOutlet(
                    name = indexed.name,
                    componentType = indexed.componentType,
                    hierarchyPath = "(inherited from base prefab)",
                    isActive = true,
                    textPreview = "",
                    yamlLine = link.line,
                    targetGoId = null
                )
            }
        }

        // Build exact Unity Hierarchy tree using `m_Children` order
        val builtNodes = HashMap<String, ParsedPrefabNode>()
        fun buildNodeForTf(tfId: String, visited: MutableSet<String>): ParsedPrefabNode? {
            if (!visited.add(tfId)) return null
            val tf = transforms[tfId] ?: return null
            val go = gos[tf.goId] ?: return null
            val compList = LinkedHashSet<String>()
            // Put outlet-declared component types first (most accurate for custom MonoBehaviours like `CustomText`)
            goOutletCompTypes[tf.goId]?.let { compList.addAll(it) }
            for (cid in go.compIds) {
                val ct = compTypes[cid]
                if (ct != null && ct != "CanvasRenderer") {
                    compList.add(ct)
                }
            }
            val txt = go.compIds.firstNotNullOfOrNull { compText[it] }.orEmpty()
            val node = ParsedPrefabNode(
                goId = tf.goId,
                name = go.name.ifBlank { "<unnamed>" },
                hierarchyPath = buildGoPath(tf.goId),
                isActive = go.isActive,
                components = compList.toList(),
                textPreview = txt,
                boundOutlets = goBoundOutlets[tf.goId].orEmpty(),
                yamlLine = go.line
            )
            builtNodes[tfId] = node
            for (childTfId in tf.childTfIds) {
                buildNodeForTf(childTfId, visited)?.let { node.children.add(it) }
            }
            return node
        }

        val roots = mutableListOf<ParsedPrefabNode>()
        val visited = HashSet<String>()
        for ((tfId, tf) in transforms) {
            if (tf.fatherId == null || tf.fatherId !in transforms) {
                buildNodeForTf(tfId, visited)?.let { roots.add(it) }
            }
        }

        return ParsedPrefabSnapshot(
            prefabName = link.prefabName,
            nioPath = nioPath,
            assetDisplayPath = displayPath,
            controllerType = link.controllerType,
            bindingLine = link.line,
            outlets = resolvedOutlets.values.toList(),
            roots = roots,
            totalNodes = builtNodes.size
        )
    }

    private fun formatAssetDisplayPath(rawRel: String, nioPath: Path?): String {
        val norm = rawRel.replace('\\', '/')
        val assetsIdx = norm.indexOf("Assets/")
        if (assetsIdx >= 0) return norm.substring(assetsIdx)
        val full = nioPath?.toString()?.replace('\\', '/')
        if (full != null) {
            val idx = full.indexOf("Assets/")
            if (idx >= 0) return full.substring(idx)
        }
        return norm
    }

    private fun extractFileId(line: String): String? {
        val idx = line.indexOf("fileID:")
        if (idx < 0) return null
        val after = line.substring(idx + 7).trimStart()
        val end = after.indexOfFirst { it == ',' || it == '}' || it.isWhitespace() }
        val raw = if (end >= 0) after.substring(0, end) else after
        return raw.trim().takeIf { it.isNotEmpty() }
    }

    private fun builtinUnityClassName(classId: Int): String? = when (classId) {
        20 -> "Camera"
        82 -> "AudioSource"
        95 -> "Animator"
        198 -> "ParticleSystem"
        222 -> "CanvasRenderer"
        223 -> "Canvas"
        225 -> "CanvasGroup"
        else -> null
    }

    private fun decodeSimpleUnityUnicode(s: String): String {
        if (!s.contains("\\u")) return s
        val sb = StringBuilder(s.length)
        var i = 0
        while (i < s.length) {
            if (i + 5 < s.length && s[i] == '\\' && s[i + 1] == 'u') {
                val hex = s.substring(i + 2, i + 6)
                val code = hex.toIntOrNull(16)
                if (code != null) {
                    sb.append(code.toChar())
                    i += 6
                    continue
                }
            }
            sb.append(s[i])
            i++
        }
        return sb.toString()
    }

    // -------------------------------------------------------------------------
    // Table & Tree Renderers
    // -------------------------------------------------------------------------

    private class OutletTableModel : AbstractTableModel() {
        private var rows: List<ParsedPrefabOutlet> = emptyList()

        fun setRows(newRows: List<ParsedPrefabOutlet>) {
            rows = newRows
            fireTableDataChanged()
        }

        fun getRow(index: Int): ParsedPrefabOutlet = rows[index]

        fun indexOfOutlet(name: String): Int = rows.indexOfFirst { it.name == name }

        override fun getRowCount(): Int = rows.size

        override fun getColumnCount(): Int = 4

        override fun getColumnName(column: Int): String = when (column) {
            0 -> "LuaOutlet (self.xxx)"
            1 -> "Unity Component"
            2 -> "Prefab Hierarchy Path"
            3 -> "In Lua"
            else -> ""
        }

        override fun getValueAt(rowIndex: Int, columnIndex: Int): Any = rows[rowIndex]
    }

    private class OutletCellRenderer(
        private val usageSupplier: () -> Map<String, List<Int>>
    ) : ColoredTableCellRenderer() {
        override fun customizeCellRenderer(
            table: JTable,
            value: Any?,
            selected: Boolean,
            hasFocus: Boolean,
            row: Int,
            column: Int
        ) {
            val item = value as? ParsedPrefabOutlet ?: return
            border = JBUI.Borders.empty(0, 6)
            when (column) {
                0 -> {
                    icon = LuaIcons.CLASS_FIELD
                    append(
                        item.name,
                        if (item.isActive) SimpleTextAttributes.REGULAR_BOLD_ATTRIBUTES
                        else SimpleTextAttributes.GRAY_ITALIC_ATTRIBUTES
                    )
                    if (!item.isActive) {
                        append("  [Hidden]", SimpleTextAttributes.GRAYED_SMALL_ATTRIBUTES)
                    }
                }
                1 -> {
                    val shortType = item.componentType.substringAfterLast('.')
                    val typeAttr = SimpleTextAttributes(
                        SimpleTextAttributes.STYLE_PLAIN,
                        JBColor(0x1D68C4, 0x6BB8FF)
                    )
                    append(shortType, typeAttr)
                    toolTipText = item.componentType
                }
                2 -> {
                    val relPath = item.hierarchyPath.substringAfter('/', item.hierarchyPath)
                    append(relPath.ifBlank { "—" }, SimpleTextAttributes.GRAYED_ATTRIBUTES)
                    if (item.textPreview.isNotBlank()) {
                        append("  \"${item.textPreview.take(28)}\"", SimpleTextAttributes.GRAY_ITALIC_ATTRIBUTES)
                    }
                    toolTipText = item.hierarchyPath
                }
                3 -> {
                    val count = usageSupplier()[item.name]?.size ?: 0
                    if (count > 0) {
                        append(
                            "$count ${if (count == 1) "use" else "uses"}",
                            SimpleTextAttributes(SimpleTextAttributes.STYLE_PLAIN, JBColor(0x2E8B57, 0x57C460))
                        )
                    } else {
                        append("unused", SimpleTextAttributes.GRAYED_SMALL_ATTRIBUTES)
                    }
                }
            }
        }
    }

    private class PrefabHierarchyCellRenderer : ColoredTreeCellRenderer() {
        override fun customizeCellRenderer(
            tree: JTree,
            value: Any?,
            selected: Boolean,
            expanded: Boolean,
            leaf: Boolean,
            row: Int,
            hasFocus: Boolean
        ) {
            val treeNode = value as? DefaultMutableTreeNode ?: return
            val node = treeNode.userObject as? ParsedPrefabNode ?: return
            icon = if (node.boundOutlets.isNotEmpty()) LuaIcons.UNITY_PREFAB else AllIcons.Nodes.Folder

            val nameAttr = when {
                !node.isActive -> SimpleTextAttributes.GRAY_ITALIC_ATTRIBUTES
                node.boundOutlets.isNotEmpty() -> SimpleTextAttributes.REGULAR_BOLD_ATTRIBUTES
                else -> SimpleTextAttributes.REGULAR_ATTRIBUTES
            }
            append(node.name, nameAttr)

            if (!node.isActive) {
                append(" [Hidden]", SimpleTextAttributes.GRAYED_SMALL_ATTRIBUTES)
            }

            if (node.boundOutlets.isNotEmpty()) {
                val badge = node.boundOutlets.joinToString(", ") { "self.$it" }
                append(
                    "   → $badge",
                    SimpleTextAttributes(SimpleTextAttributes.STYLE_BOLD, JBColor(0x2E8B57, 0x57C460))
                )
            }

            val interestingComps = node.components.filterNot { it == "RectTransform" || it == "Transform" }
            if (interestingComps.isNotEmpty()) {
                append(
                    "  [${interestingComps.joinToString(", ")}]",
                    SimpleTextAttributes(SimpleTextAttributes.STYLE_PLAIN, JBColor(0x1D68C4, 0x6BB8FF))
                )
            }

            if (node.textPreview.isNotBlank()) {
                append("  \"${node.textPreview.take(32)}\"", SimpleTextAttributes.GRAY_ITALIC_ATTRIBUTES)
            }
        }
    }
}

/**
 * Lightweight navigable PSI element returned by `LuaCrossLangGotoHandler` when `Cmd+Click` / `Cmd+B`
 * targets a Unity `.prefab` `LuaOutlet` binding.
 *
 * Instead of dumping raw unreadable `.prefab` YAML into the Lua IDE editor, clicking opens the
 * interactive `LuaUnityPrefabInspectorPopup` focused directly on the clicked outlet!
 */
class LuaPrefabOutletNavElement(
    private val contextElement: PsiElement,
    private val className: String,
    private val outletName: String,
    private val prefabs: List<PrefabClassLinkData>
) : FakePsiElement() {

    override fun getParent(): PsiElement = contextElement

    override fun getName(): String = outletName

    override fun getPresentableText(): String {
        val comp = prefabs.firstNotNullOfOrNull { p ->
            p.outlets.firstOrNull { it.name == outletName }?.componentType
        }
        return if (!comp.isNullOrBlank()) {
            "LuaOutlet: $outletName ($comp)"
        } else {
            "LuaOutlet: $outletName"
        }
    }

    override fun getLocationString(): String {
        val prefabName = prefabs.firstOrNull()?.prefabName
        return if (!prefabName.isNullOrBlank()) "$prefabName.prefab" else "Unity Prefab"
    }

    override fun getIcon(open: Boolean): Icon = LuaIcons.UNITY_PREFAB

    override fun canNavigate(): Boolean = prefabs.isNotEmpty()

    override fun canNavigateToSource(): Boolean = prefabs.isNotEmpty()

    override fun navigate(requestFocus: Boolean) {
        val project = contextElement.project
        if (project.isDisposed) return
        ApplicationManager.getApplication().invokeLater {
            if (!project.isDisposed) {
                LuaUnityPrefabInspectorPopup.show(
                    project = project,
                    className = className,
                    prefabs = prefabs,
                    initialFocusOutlet = outletName
                )
            }
        }
    }
}
