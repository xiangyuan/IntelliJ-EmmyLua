package com.tang.intellij.lua.lsp

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonPrimitive
import com.intellij.find.actions.ShowUsagesAction
import com.intellij.find.usages.api.PsiUsage
import com.intellij.find.usages.api.SearchTarget
import com.intellij.find.usages.api.Usage
import com.intellij.find.usages.api.UsageHandler
import com.intellij.find.usages.api.UsageSearchParameters
import com.intellij.find.usages.api.UsageSearcher
import com.intellij.model.Pointer
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.editor.Document
import com.intellij.openapi.editor.Editor
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.util.TextRange
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.backend.presentation.TargetPresentation
import com.intellij.platform.lsp.api.LspClient
import com.intellij.psi.PsiManager
import com.intellij.psi.search.GlobalSearchScope
import com.intellij.ui.awt.RelativePoint
import com.intellij.util.AbstractQuery
import com.intellij.util.Processor
import com.intellij.util.Query
import com.tang.intellij.lua.lang.LuaIcons
import org.eclipse.lsp4j.Command
import org.eclipse.lsp4j.Location
import org.eclipse.lsp4j.Position
import org.eclipse.lsp4j.Range
import java.awt.event.MouseEvent
import java.net.URI
import java.nio.file.Paths

/**
 * Handles client-side LSP CodeLens/Command reference popups (`editor.action.showReferences`
 * and `emmy.showReferences`) emitted by `emmy_luals`, opening IntelliJ/Rider's native
 * Show Usages popup (with preview, navigation, and Pin to Find Tool Window support).
 */
object LuaLspCodeLensShowReferencesHelper {
    private val log = Logger.getInstance(LuaLspCodeLensShowReferencesHelper::class.java)

    private val SHOW_REFERENCES_COMMANDS = setOf(
        "editor.action.showReferences",
        "emmy.showReferences"
    )

    fun isShowReferencesCommand(command: Command?): Boolean {
        val name = command?.command ?: return false
        return name in SHOW_REFERENCES_COMMANDS
    }

    fun showReferences(
        lspClient: LspClient,
        contextFile: VirtualFile,
        command: Command,
        mouseEvent: MouseEvent?
    ) {
        val project = lspClient.project
        if (project.isDisposed) return

        val args = command.arguments.orEmpty()
        val originUri = args.getOrNull(0)?.let(::asString)
        val originFile = originUri?.let { resolveUriToVirtualFile(lspClient, it) } ?: contextFile
        val originPos = args.getOrNull(1)?.let(::parsePosition) ?: Position(0, 0)

        val parsedRawLocations = args.getOrNull(2)?.let { parseLocations(lspClient, it) }
        val precomputedLocations = parsedRawLocations?.let { locs ->
            filterAndDeduplicateLocations(locs, originFile, originPos, command.title)
        }

        val (symbolName, originDocStamp) = ReadAction.compute<Pair<String, Long>, RuntimeException> {
            val doc = FileDocumentManager.getInstance().getDocument(originFile)
            val name = extractSymbolName(doc, originPos) ?: originFile.nameWithoutExtension
            val stamp = doc?.modificationStamp ?: -1L
            name to stamp
        }

        val target = LuaLspCodeLensSearchTarget(
            project = project,
            originFile = originFile,
            originLine = originPos.line,
            originCharacter = originPos.character,
            symbolName = symbolName,
            precomputedLocations = precomputedLocations,
            originDocStamp = originDocStamp
        )

        val invokeUi = Runnable {
            if (project.isDisposed) return@Runnable
            try {
                val selectedEditor = FileEditorManager.getInstance(project).selectedTextEditor
                val matchingEditor = selectedEditor?.takeIf {
                    FileDocumentManager.getInstance().getFile(it.document) == originFile
                } ?: selectedEditor

                val popupPoint = resolvePopupPoint(mouseEvent, matchingEditor)
                ShowUsagesAction.startFindUsagesWithResult(
                    project,
                    target,
                    popupPoint,
                    matchingEditor,
                    GlobalSearchScope.allScope(project)
                )
            } catch (t: Throwable) {
                log.warn("Failed to open Show Usages popup for LSP CodeLens '${command.title}'", t)
            }
        }

        val app = ApplicationManager.getApplication()
        if (app.isDispatchThread) {
            invokeUi.run()
        } else {
            app.invokeLater(invokeUi)
        }
    }

    private fun resolvePopupPoint(mouseEvent: MouseEvent?, editor: Editor?): RelativePoint {
        if (mouseEvent != null && mouseEvent.component != null && mouseEvent.component.isShowing) {
            return RelativePoint(mouseEvent)
        }
        if (editor != null && editor.contentComponent.isShowing) {
            return JBPopupFactory.getInstance().guessBestPopupLocation(editor)
        }
        return RelativePoint.getNorthWestOf(
            com.intellij.openapi.wm.WindowManager.getInstance().findVisibleFrame()?.rootPane
                ?: javax.swing.JPanel()
        )
    }

    /**
     * `emmylua_ls` resolves member CodeLenses with `include_declaration = true` and displays
     * `ref_count = results.len() - 1`, so `locations` includes the declaration itself at
     * `(originFile, originPos)`. Deduplicate and strip that exact self-declaration entry so
     * the popup matches the displayed count (e.g. `23 usages`).
     */
    private fun filterAndDeduplicateLocations(
        raw: List<LspReferenceLocation>,
        originFile: VirtualFile,
        originPos: Position,
        title: String?
    ): List<LspReferenceLocation> {
        val seen = LinkedHashSet<String>(raw.size)
        val deduped = ArrayList<LspReferenceLocation>(raw.size)
        for (loc in raw) {
            val key = "${loc.file.path}:${loc.startLine}:${loc.startCharacter}:${loc.endLine}:${loc.endCharacter}"
            if (seen.add(key)) {
                deduped.add(loc)
            }
        }

        val expectedCount = title?.trim()?.substringBefore(' ')?.toIntOrNull()
        val withoutSelf = deduped.filterNot { loc ->
            loc.file == originFile &&
                loc.startLine == originPos.line &&
                loc.startCharacter == originPos.character
        }

        return when {
            expectedCount != null && withoutSelf.size == expectedCount -> withoutSelf
            withoutSelf.size < deduped.size && (expectedCount == null || deduped.size > expectedCount) -> withoutSelf
            else -> deduped
        }
    }

    private fun extractSymbolName(doc: Document?, pos: Position): String? {
        if (doc == null || pos.line < 0 || pos.line >= doc.lineCount) return null
        val lineStart = doc.getLineStartOffset(pos.line)
        val lineEnd = doc.getLineEndOffset(pos.line)
        val lineText = doc.charsSequence.subSequence(lineStart, lineEnd).toString()
        if (lineText.isEmpty()) return null

        val col = pos.character.coerceIn(0, (lineText.length - 1).coerceAtLeast(0))
        var start = col
        while (start > 0 && isLuaIdentChar(lineText[start - 1])) start--
        var end = col
        while (end < lineText.length && isLuaIdentChar(lineText[end])) end++
        val ident = lineText.substring(start, end).trim()
        return ident.ifEmpty { null }
    }

    private fun isLuaIdentChar(ch: Char): Boolean {
        return ch.isLetterOrDigit() || ch == '_'
    }

    private fun parsePosition(raw: Any?): Position? {
        return when (raw) {
            is Position -> raw
            is JsonObject -> {
                val line = raw.get("line")?.asInt ?: return null
                val character = raw.get("character")?.asInt ?: 0
                Position(line, character)
            }
            is Map<*, *> -> {
                val line = asInt(raw["line"]) ?: return null
                val character = asInt(raw["character"]) ?: 0
                Position(line, character)
            }
            else -> null
        }
    }

    private fun parseRange(raw: Any?): Range? {
        return when (raw) {
            is Range -> raw
            is JsonObject -> {
                val start = parsePosition(raw.get("start")) ?: return null
                val end = parsePosition(raw.get("end")) ?: start
                Range(start, end)
            }
            is Map<*, *> -> {
                val start = parsePosition(raw["start"]) ?: return null
                val end = parsePosition(raw["end"]) ?: start
                Range(start, end)
            }
            else -> null
        }
    }

    private fun parseLocations(client: LspClient, raw: Any?): List<LspReferenceLocation>? {
        val items: List<Any?> = when (raw) {
            is JsonArray -> raw.map { it }
            is List<*> -> raw
            else -> return null
        }
        val result = ArrayList<LspReferenceLocation>(items.size)
        for (item in items) {
            when (item) {
                is Location -> {
                    val vf = resolveUriToVirtualFile(client, item.uri) ?: continue
                    val start = item.range?.start ?: Position(0, 0)
                    val end = item.range?.end ?: start
                    result.add(LspReferenceLocation(vf, start.line, start.character, end.line, end.character))
                }
                is JsonObject -> {
                    val uri = asString(item.get("uri")) ?: continue
                    val vf = resolveUriToVirtualFile(client, uri) ?: continue
                    val range = parseRange(item.get("range")) ?: continue
                    result.add(
                        LspReferenceLocation(
                            vf,
                            range.start.line,
                            range.start.character,
                            range.end.line,
                            range.end.character
                        )
                    )
                }
                is Map<*, *> -> {
                    val uri = asString(item["uri"]) ?: continue
                    val vf = resolveUriToVirtualFile(client, uri) ?: continue
                    val range = parseRange(item["range"]) ?: continue
                    result.add(
                        LspReferenceLocation(
                            vf,
                            range.start.line,
                            range.start.character,
                            range.end.line,
                            range.end.character
                        )
                    )
                }
            }
        }
        return result
    }

    private fun asString(raw: Any?): String? = when (raw) {
        is String -> raw
        is JsonPrimitive -> if (raw.isString) raw.asString else raw.toString()
        is JsonElement -> if (raw.isJsonPrimitive) raw.asString else null
        else -> null
    }

    private fun asInt(raw: Any?): Int? = when (raw) {
        is Number -> raw.toInt()
        is JsonPrimitive -> if (raw.isNumber) raw.asInt else raw.asString.toIntOrNull()
        is String -> raw.toIntOrNull()
        else -> null
    }

    internal fun resolveUriToVirtualFile(client: LspClient, uri: String?): VirtualFile? {
        if (uri.isNullOrBlank()) return null
        client.descriptor.findFileByUri(uri)?.let { return it }
        return try {
            val parsed = URI(uri)
            if (parsed.scheme == "file") {
                val nioPath = Paths.get(parsed)
                LocalFileSystem.getInstance().findFileByNioFile(nioPath)
                    ?: LocalFileSystem.getInstance().refreshAndFindFileByNioFile(nioPath)
            } else {
                null
            }
        } catch (_: Throwable) {
            null
        }
    }

    internal fun toSafeTextRange(doc: Document, loc: LspReferenceLocation): TextRange? {
        if (doc.lineCount <= 0) return null
        val startLine = loc.startLine.coerceIn(0, doc.lineCount - 1)
        val endLine = loc.endLine.coerceIn(startLine, doc.lineCount - 1)
        val startLineStart = doc.getLineStartOffset(startLine)
        val startLineEnd = doc.getLineEndOffset(startLine)
        val startOffset = (startLineStart + loc.startCharacter.coerceAtLeast(0))
            .coerceIn(startLineStart, startLineEnd)

        val endLineStart = doc.getLineStartOffset(endLine)
        val endLineEnd = doc.getLineEndOffset(endLine)
        var endOffset = (endLineStart + loc.endCharacter.coerceAtLeast(0))
            .coerceIn(endLineStart, endLineEnd)

        if (endOffset <= startOffset) {
            endOffset = (startOffset + 1).coerceAtMost(doc.textLength)
        }
        if (startOffset > endOffset || startOffset < 0 || endOffset > doc.textLength) {
            return null
        }
        return TextRange(startOffset, endOffset)
    }
}

class LuaLspCodeLensSearchTarget(
    val project: Project,
    val originFile: VirtualFile,
    val originLine: Int,
    val originCharacter: Int,
    val symbolName: String,
    val precomputedLocations: List<LspReferenceLocation>?,
    val originDocStamp: Long
) : SearchTarget {

    override fun createPointer(): Pointer<out SearchTarget> {
        return Pointer.hardPointer(this)
    }

    override fun presentation(): TargetPresentation {
        return TargetPresentation.builder(symbolName)
            .icon(LuaIcons.CLASS_METHOD)
            .locationText(originFile.name)
            .presentation()
    }

    override val usageHandler: UsageHandler = UsageHandler.createEmptyUsageHandler(symbolName)

    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is LuaLspCodeLensSearchTarget) return false
        return project == other.project &&
            originFile == other.originFile &&
            originLine == other.originLine &&
            originCharacter == other.originCharacter &&
            symbolName == other.symbolName
    }

    override fun hashCode(): Int {
        var result = project.hashCode()
        result = 31 * result + originFile.hashCode()
        result = 31 * result + originLine
        result = 31 * result + originCharacter
        result = 31 * result + symbolName.hashCode()
        return result
    }
}

class LuaLspCodeLensUsageSearcher : UsageSearcher {
    override fun collectSearchRequest(parameters: UsageSearchParameters): Query<out Usage>? {
        val target = parameters.target as? LuaLspCodeLensSearchTarget ?: return null
        return object : AbstractQuery<Usage>() {
            override fun processResults(consumer: Processor<in Usage>): Boolean {
                val project = target.project
                if (project.isDisposed) return true

                val currentStamp = ReadAction.compute<Long, RuntimeException> {
                    FileDocumentManager.getInstance().getDocument(target.originFile)?.modificationStamp ?: -1L
                }

                val locations = if (
                    target.precomputedLocations != null &&
                    target.originDocStamp >= 0 &&
                    currentStamp == target.originDocStamp
                ) {
                    target.precomputedLocations
                } else {
                    LuaLspLifecycleBridge.instance.findReferencesViaLsp(
                        project = project,
                        file = target.originFile,
                        zeroBasedLine = target.originLine,
                        zeroBasedCharacter = target.originCharacter,
                        includeDeclaration = false
                    )
                }

                if (locations.isEmpty()) return true

                return ReadAction.compute<Boolean, RuntimeException> {
                    val psiManager = PsiManager.getInstance(project)
                    val docManager = FileDocumentManager.getInstance()
                    for (loc in locations) {
                        if (!loc.file.isValid) continue
                        val psiFile = psiManager.findFile(loc.file) ?: continue
                        val doc = docManager.getDocument(loc.file) ?: continue
                        val range = LuaLspCodeLensShowReferencesHelper.toSafeTextRange(doc, loc) ?: continue
                        if (!consumer.process(PsiUsage.textUsage(psiFile, range))) {
                            return@compute false
                        }
                    }
                    true
                }
            }
        }
    }
}
