package com.tang.intellij.lua.lsp

import com.google.gson.Gson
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
    private val localGson = Gson()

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
        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val originIsStub = sourceIndex.isGeneratedStubFile(originFile)
        val precomputedLocations = parsedRawLocations?.let { locs ->
            val userOnly = if (originIsStub) locs else locs.filterNot { sourceIndex.isGeneratedStubFile(it.file) }
            filterAndDeduplicateLocations(userOnly, originFile, originPos, command.title)
        }

        log.info(
            "CodeLens '${command.title}' (${command.command}) at ${originFile.name}:${originPos.line}:${originPos.character} -> " +
                "rawArgs=${args.size} (${args.joinToString { it?.javaClass?.name ?: "null" }}), " +
                "parsedRaw=${parsedRawLocations?.size ?: -1}, precomputed=${precomputedLocations?.size ?: -1}"
        )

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
                originPos.line in loc.startLine..loc.endLine &&
                (loc.startLine != loc.endLine || originPos.character in loc.startCharacter..loc.endCharacter)
        }

        return when {
            expectedCount == 0 -> withoutSelf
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

    /**
     * Converts any LSP command argument into our plugin's `com.google.gson.JsonElement`.
     * Crucial because IntelliJ's `intellij.libraries.eclipse.lsp4j` deserializes `Command.arguments`
     * with the platform's `intellij.libraries.gson` classloader, which is distinct from our
     * bundled `gson-2.8.6.jar` classloader (so direct `is JsonObject` / `is JsonArray` checks fail!).
     */
    private fun normalizeToJsonElement(raw: Any?): JsonElement? {
        if (raw == null) return null
        if (raw is JsonElement) return raw
        if (raw is String) return JsonPrimitive(raw)
        if (raw is Number) return JsonPrimitive(raw)
        if (raw is Boolean) return JsonPrimitive(raw)
        val className = raw.javaClass.name
        if (className.startsWith("com.google.gson.Json")) {
            return try {
                localGson.fromJson(raw.toString(), JsonElement::class.java)
            } catch (_: Throwable) {
                null
            }
        }
        return try {
            localGson.toJsonTree(raw)
        } catch (_: Throwable) {
            null
        }
    }

    private fun parsePosition(raw: Any?): Position? {
        if (raw is Position) return raw
        if (raw is Map<*, *>) {
            val line = asInt(raw["line"]) ?: return null
            val character = asInt(raw["character"]) ?: 0
            return Position(line, character)
        }
        val json = normalizeToJsonElement(raw)?.takeIf { it.isJsonObject }?.asJsonObject ?: return null
        val line = asInt(json.get("line")) ?: return null
        val character = asInt(json.get("character")) ?: 0
        return Position(line, character)
    }

    private fun parseRange(raw: Any?): Range? {
        if (raw is Range) return raw
        if (raw is Map<*, *>) {
            val start = parsePosition(raw["start"]) ?: return null
            val end = parsePosition(raw["end"]) ?: start
            return Range(start, end)
        }
        val json = normalizeToJsonElement(raw)?.takeIf { it.isJsonObject }?.asJsonObject ?: return null
        val start = parsePosition(json.get("start")) ?: return null
        val end = parsePosition(json.get("end")) ?: start
        return Range(start, end)
    }

    private fun parseLocations(client: LspClient, raw: Any?): List<LspReferenceLocation>? {
        val result = mutableListOf<LspReferenceLocation>()
        if (raw is List<*>) {
            for (item in raw) {
                parseSingleLocation(client, item)?.let(result::add)
            }
            return result
        }
        val array = normalizeToJsonElement(raw)?.takeIf { it.isJsonArray }?.asJsonArray ?: return null
        for (item in array) {
            parseSingleLocation(client, item)?.let(result::add)
        }
        return result
    }

    private fun parseSingleLocation(client: LspClient, item: Any?): LspReferenceLocation? {
        if (item == null) return null
        if (item is Location) {
            val vf = resolveUriToVirtualFile(client, item.uri) ?: return null
            val start = item.range?.start ?: Position(0, 0)
            val end = item.range?.end ?: start
            return LspReferenceLocation(vf, start.line, start.character, end.line, end.character)
        }
        if (item is Map<*, *>) {
            val uri = asString(item["uri"]) ?: return null
            val vf = resolveUriToVirtualFile(client, uri) ?: return null
            val range = parseRange(item["range"]) ?: return null
            return LspReferenceLocation(
                vf,
                range.start.line,
                range.start.character,
                range.end.line,
                range.end.character
            )
        }
        val obj = normalizeToJsonElement(item)?.takeIf { it.isJsonObject }?.asJsonObject ?: return null
        val uri = asString(obj.get("uri")) ?: return null
        val vf = resolveUriToVirtualFile(client, uri) ?: return null
        val range = parseRange(obj.get("range")) ?: return null
        return LspReferenceLocation(
            vf,
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character
        )
    }

    private fun asString(raw: Any?): String? {
        if (raw is String) return raw
        val json = normalizeToJsonElement(raw) ?: return null
        return if (json.isJsonPrimitive) json.asString else null
    }

    private fun asInt(raw: Any?): Int? {
        if (raw is Number) return raw.toInt()
        if (raw is String) return raw.toIntOrNull()
        val json = normalizeToJsonElement(raw) ?: return null
        if (!json.isJsonPrimitive) return null
        val prim = json.asJsonPrimitive
        return if (prim.isNumber) prim.asInt else prim.asString.toIntOrNull()
    }

    internal fun resolveUriToVirtualFile(client: LspClient, uri: String?): VirtualFile? {
        if (uri.isNullOrBlank()) return null
        client.descriptor.findFileByUri(uri)?.let { return it }
        return try {
            val parsed = URI(uri)
            if (parsed.scheme == "file") {
                val nioPath = Paths.get(parsed)
                val lfs = LocalFileSystem.getInstance()
                lfs.findFileByNioFile(nioPath) ?: if (!ApplicationManager.getApplication().isReadAccessAllowed) {
                    lfs.refreshAndFindFileByNioFile(nioPath)
                } else {
                    null
                }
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
    private val log = Logger.getInstance(LuaLspCodeLensUsageSearcher::class.java)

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

                if (locations.isEmpty()) {
                    log.info("LuaLspCodeLensUsageSearcher: 0 locations for '${target.symbolName}' (${target.originFile.name}:${target.originLine}:${target.originCharacter})")
                    return true
                }

                var emitted = 0
                val sourceIndex = LuaSourceIndexService.getInstance(project)
                val originIsStub = sourceIndex.isGeneratedStubFile(target.originFile)
                val completed = ReadAction.compute<Boolean, RuntimeException> {
                    val psiManager = PsiManager.getInstance(project)
                    val docManager = FileDocumentManager.getInstance()
                    for (loc in locations) {
                        if (!loc.file.isValid) continue
                        if (!originIsStub && sourceIndex.isGeneratedStubFile(loc.file)) continue
                        val psiFile = psiManager.findFile(loc.file) ?: continue
                        val doc = docManager.getDocument(loc.file) ?: continue
                        val range = LuaLspCodeLensShowReferencesHelper.toSafeTextRange(doc, loc) ?: continue
                        emitted++
                        if (!consumer.process(PsiUsage.textUsage(psiFile, range))) {
                            return@compute false
                        }
                    }
                    true
                }
                log.info("LuaLspCodeLensUsageSearcher: emitted $emitted/${locations.size} usages for '${target.symbolName}'")
                return completed
            }
        }
    }
}
