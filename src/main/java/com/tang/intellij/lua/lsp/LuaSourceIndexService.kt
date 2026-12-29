package com.tang.intellij.lua.lsp

import com.google.gson.Gson
import com.google.gson.annotations.SerializedName
import com.intellij.codeInsight.daemon.DaemonCodeAnalyzer
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.Service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiManager
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.Paths
import java.util.concurrent.atomic.AtomicBoolean

data class IndexedSourceLocation(
    val file: String = "",
    val line: Int = 1,
    val kind: String = "",
    val owner: String? = null
)

data class PrefabOutletPreviewData(
    val name: String = "",
    val componentType: String = ""
)

data class PrefabClassLinkData(
    val file: String = "",
    val line: Int = 1,
    val prefabName: String = "",
    val outletCount: Int = 0,
    val controllerType: String? = null,
    val sampleOutlets: List<String> = emptyList(),
    val outlets: List<PrefabOutletPreviewData> = emptyList()
)

data class CsCallbackSiteData(
    val file: String = "",
    val line: Int = 1,
    val csClass: String? = null,
    val snippet: String = ""
)

data class SourceIndexData(
    val symbols: Map<String, IndexedSourceLocation> = emptyMap(),
    @SerializedName("stringTargets")
    val stringTargets: Map<String, IndexedSourceLocation> = emptyMap(),
    @SerializedName("luaModules")
    val luaModules: Map<String, String> = emptyMap(),
    @SerializedName("memberIndex")
    val memberIndex: Map<String, List<IndexedSourceLocation>> = emptyMap(),
    @SerializedName("classMembers")
    val classMembers: Map<String, List<String>> = emptyMap(),
    @SerializedName("classPrefabs")
    val classPrefabs: Map<String, List<PrefabClassLinkData>> = emptyMap(),
    @SerializedName("classSupers")
    val classSupers: Map<String, List<String>> = emptyMap(),
    @SerializedName("classSubclasses")
    val classSubclasses: Map<String, List<String>> = emptyMap(),
    @SerializedName("csLuaCallbacks")
    val csLuaCallbacks: Map<String, List<CsCallbackSiteData>> = emptyMap()
)

@Service(Service.Level.PROJECT)
class LuaSourceIndexService(private val project: Project) {
    private val log = Logger.getInstance(LuaSourceIndexService::class.java)
    private val gson = Gson()
    private val reloading = AtomicBoolean(false)

    @Volatile
    private var cachedMtime: Long = -1L

    @Volatile
    private var lastStatCheckMs: Long = 0L

    @Volatile
    private var cachedData: SourceIndexData = SourceIndexData()

    /**
     * Always non-blocking (`O(1)` in-memory read): NEVER parses 13–22 MB `source_index.json`
     * synchronously inside a ReadAction or on the EDT! If the file on disk is newer than the
     * cached snapshot, kicks off an asynchronous background reload and returns the current
     * cached snapshot immediately so typing, completion, and gutter passes never stall.
     */
    fun getIndex(): SourceIndexData {
        val now = System.currentTimeMillis()
        if (now - lastStatCheckMs >= 3000L && !reloading.get()) {
            lastStatCheckMs = now
            val basePath = project.basePath
            if (basePath != null) {
                val indexPath = Paths.get(basePath, ".emmy", "generated", "source_index.json")
                try {
                    if (Files.isRegularFile(indexPath)) {
                        val mtime = Files.getLastModifiedTime(indexPath).toMillis()
                        if (mtime != cachedMtime) {
                            reloadAsync(refreshEditorsWhenLoaded = cachedMtime < 0L)
                        }
                    }
                } catch (_: Throwable) {
                }
            }
        }
        return cachedData
    }

    /**
     * Reloads `.emmy/generated/source_index.json` asynchronously on a pooled thread.
     */
    fun reloadAsync(refreshEditorsWhenLoaded: Boolean = false) {
        if (project.isDisposed) return
        val basePath = project.basePath ?: return
        val indexPath = Paths.get(basePath, ".emmy", "generated", "source_index.json")
        if (!reloading.compareAndSet(false, true)) return

        ApplicationManager.getApplication().executeOnPooledThread {
            try {
                if (project.isDisposed || !Files.isRegularFile(indexPath)) return@executeOnPooledThread
                val mtime = Files.getLastModifiedTime(indexPath).toMillis()
                if (mtime == cachedMtime) return@executeOnPooledThread
                val wasEmpty = cachedMtime < 0L
                val json = Files.readString(indexPath, StandardCharsets.UTF_8)
                val parsed = gson.fromJson(json, SourceIndexData::class.java) ?: SourceIndexData()
                cachedData = parsed
                cachedMtime = mtime
                lastStatCheckMs = System.currentTimeMillis()

                if ((refreshEditorsWhenLoaded || wasEmpty) && !project.isDisposed) {
                    ApplicationManager.getApplication().invokeLater {
                        if (!project.isDisposed) {
                            DaemonCodeAnalyzer.getInstance(project).restart()
                            LuaLspStatusBarWidgetFactory.updateNow(project)
                        }
                    }
                }
            } catch (t: Throwable) {
                log.warn("Failed to load .emmy/generated/source_index.json", t)
            } finally {
                reloading.set(false)
            }
        }
    }

    fun resolveSymbol(key: String): IndexedSourceLocation? {
        val idx = getIndex()
        idx.symbols[key]?.let { return it }
        // Try toggling `.` and `:` for method lookups
        val lastDot = key.lastIndexOf('.')
        if (lastDot > 0) {
            val colonKey = key.substring(0, lastDot) + ":" + key.substring(lastDot + 1)
            idx.symbols[colonKey]?.let { return it }
        }
        val lastColon = key.lastIndexOf(':')
        if (lastColon > 0) {
            val dotKey = key.substring(0, lastColon) + "." + key.substring(lastColon + 1)
            idx.symbols[dotKey]?.let { return it }
        }
        return null
    }

    fun resolveStringTarget(callName: String, key: String): IndexedSourceLocation? {
        val idx = getIndex()
        idx.stringTargets["$callName:$key"]?.let { return it }
        val shortCall = callName.substringAfterLast('.').substringAfterLast(':')
        idx.stringTargets["$shortCall:$key"]?.let { return it }
        if (shortCall in setOf("FindUI", "GetUI", "Find", "FindChild")) {
            idx.stringTargets["UI:$key"]?.let { return it }
        }
        return null
    }

    fun resolveLuaModule(moduleName: String): String? {
        val idx = getIndex()
        val normalized = moduleName.trim().replace('/', '.').removeSuffix(".lua.txt").removeSuffix(".lua")
        idx.luaModules[normalized]?.let { return it }
        val shortName = normalized.substringAfterLast('.')
        return idx.luaModules[shortName]
    }

    fun resolveMemberCandidates(memberName: String): List<IndexedSourceLocation> {
        return getIndex().memberIndex[memberName].orEmpty()
    }

    fun getClassMembers(owner: String?): Set<String> {
        if (owner.isNullOrBlank()) return emptySet()
        return getIndex().classMembers[owner]?.toSet().orEmpty()
    }

    fun getBoundPrefabs(className: String?): List<PrefabClassLinkData> {
        if (className.isNullOrBlank()) return emptyList()
        return getIndex().classPrefabs[className].orEmpty()
    }

    fun getBoundPrefabsForFile(file: VirtualFile?): List<Pair<String, List<PrefabClassLinkData>>> {
        if (file == null) return emptyList()
        val rel = toRelativePosixPath(file) ?: return emptyList()
        val idx = getIndex()
        val result = mutableListOf<Pair<String, List<PrefabClassLinkData>>>()
        for ((cls, links) in idx.classPrefabs) {
            if (links.isEmpty()) continue
            val loc = idx.symbols[cls]
            if (loc != null && loc.file.equals(rel, ignoreCase = com.intellij.openapi.util.SystemInfo.isWindows)) {
                result.add(cls to links)
            }
        }
        if (result.isEmpty()) {
            // Fallback: match by file stem (e.g. `GameStartInit.lua` -> `GameStartInit`)
            val stem = file.name.removeSuffix(".lua.txt").removeSuffix(".lua")
            val links = idx.classPrefabs[stem]
            if (!links.isNullOrEmpty()) {
                result.add(stem to links)
            }
        }
        return result
    }

    fun getCsCallbackSites(methodName: String?): List<CsCallbackSiteData> {
        if (methodName.isNullOrBlank()) return emptyList()
        return getIndex().csLuaCallbacks[methodName].orEmpty()
    }

    fun getDirectSupers(className: String?): List<String> {
        if (className.isNullOrBlank()) return emptyList()
        return getIndex().classSupers[className].orEmpty()
    }

    fun getAllSubclasses(className: String?, maxCount: Int = 64): List<Pair<String, IndexedSourceLocation>> {
        if (className.isNullOrBlank()) return emptyList()
        val idx = getIndex()
        val direct = idx.classSubclasses[className].orEmpty()
        if (direct.isEmpty()) return emptyList()

        val visited = LinkedHashSet<String>()
        val queue = ArrayDeque<String>()
        visited.add(className)
        for (sub in direct) {
            if (visited.add(sub)) queue.add(sub)
        }
        val result = mutableListOf<Pair<String, IndexedSourceLocation>>()
        while (queue.isNotEmpty() && result.size < maxCount) {
            val cur = queue.removeFirst()
            idx.symbols[cur]?.let { result.add(cur to it) }
            for (next in idx.classSubclasses[cur].orEmpty()) {
                if (visited.add(next)) queue.add(next)
            }
        }
        return result
    }

    fun findSuperMethodOverrides(
        className: String?,
        methodName: String?
    ): List<Pair<String, IndexedSourceLocation>> {
        if (className.isNullOrBlank() || methodName.isNullOrBlank()) return emptyList()
        val idx = getIndex()
        val directSupers = idx.classSupers[className].orEmpty()
        if (directSupers.isEmpty()) return emptyList()

        val visited = HashSet<String>()
        val queue = ArrayDeque<String>()
        visited.add(className)
        for (sup in directSupers) {
            if (visited.add(sup)) queue.add(sup)
        }
        val found = mutableListOf<Pair<String, IndexedSourceLocation>>()
        while (queue.isNotEmpty() && found.size < 8) {
            val sup = queue.removeFirst()
            val loc = idx.symbols["$sup:$methodName"] ?: idx.symbols["$sup.$methodName"]
            if (loc != null) {
                found.add(sup to loc)
            }
            for (parentSup in idx.classSupers[sup].orEmpty()) {
                if (visited.add(parentSup)) queue.add(parentSup)
            }
        }
        return found
    }

    fun findOverridingSubclassMethods(
        className: String?,
        methodName: String?,
        maxCount: Int = 48
    ): List<Pair<String, IndexedSourceLocation>> {
        if (className.isNullOrBlank() || methodName.isNullOrBlank()) return emptyList()
        val idx = getIndex()
        val directSubs = idx.classSubclasses[className].orEmpty()
        if (directSubs.isEmpty()) return emptyList()

        val visited = HashSet<String>()
        val queue = ArrayDeque<String>()
        visited.add(className)
        for (sub in directSubs) {
            if (visited.add(sub)) queue.add(sub)
        }
        val found = mutableListOf<Pair<String, IndexedSourceLocation>>()
        while (queue.isNotEmpty() && found.size < maxCount) {
            val sub = queue.removeFirst()
            val loc = idx.symbols["$sub:$methodName"] ?: idx.symbols["$sub.$methodName"]
            if (loc != null) {
                found.add(sub to loc)
            }
            for (childSub in idx.classSubclasses[sub].orEmpty()) {
                if (visited.add(childSub)) queue.add(childSub)
            }
        }
        return found
    }

    fun toRelativePosixPath(file: VirtualFile): String? {
        val basePath = project.basePath ?: return null
        val normFile = file.path.replace('\\', '/')
        val normBase = basePath.replace('\\', '/').trimEnd('/')
        return if (normFile.startsWith(normBase, ignoreCase = com.intellij.openapi.util.SystemInfo.isWindows)) {
            normFile.substring(normBase.length).trimStart('/')
        } else {
            null
        }
    }

    fun isGeneratedStubFile(file: VirtualFile?): Boolean {
        if (file == null) return false
        val path = file.path.replace('\\', '/')
        return path.contains("/.emmy/generated/") || path.contains("/.emmy/unity-api/")
    }

    /**
     * Inspects a generated `.d.lua` stub around `zeroBasedLine` for `-- @emmy-source: <rel>:<line>`.
     */
    fun extractEmmySourceMarker(stubFile: VirtualFile, zeroBasedLine: Int): IndexedSourceLocation? {
        val doc = FileDocumentManager.getInstance().getDocument(stubFile)
        val lines: List<String> = if (doc != null) {
            val start = (zeroBasedLine - 16).coerceAtLeast(0)
            val end = (zeroBasedLine + 1).coerceAtMost((doc.lineCount - 1).coerceAtLeast(0))
            (start..end).map { ln ->
                val s = doc.getLineStartOffset(ln)
                val e = doc.getLineEndOffset(ln)
                doc.charsSequence.subSequence(s, e).toString()
            }
        } else {
            try {
                val all = String(stubFile.contentsToByteArray(), StandardCharsets.UTF_8).lines()
                val start = (zeroBasedLine - 16).coerceAtLeast(0)
                val end = (zeroBasedLine + 1).coerceAtMost((all.size - 1).coerceAtLeast(0))
                if (all.isEmpty()) emptyList() else all.subList(start, end + 1)
            } catch (_: Throwable) {
                emptyList()
            }
        }

        // Walk upward from the target line so the closest marker above the declaration wins
        for (raw in lines.asReversed()) {
            val trimmed = raw.trim()
            if (trimmed.startsWith(EMMY_SOURCE_TAG)) {
                val payload = trimmed.removePrefix(EMMY_SOURCE_TAG).trim()
                val lastColon = payload.lastIndexOf(':')
                if (lastColon > 0) {
                    val relFile = payload.substring(0, lastColon).trim()
                    val lineNum = payload.substring(lastColon + 1).trim().toIntOrNull() ?: 1
                    return IndexedSourceLocation(file = relFile, line = lineNum, kind = "marker")
                }
            }
        }
        return null
    }

    fun resolveNioPath(relOrAbsFile: String): Path? {
        if (relOrAbsFile.isBlank()) return null
        val targetPath = Paths.get(relOrAbsFile)
        if (targetPath.isAbsolute) return targetPath.normalize()
        val basePath = project.basePath ?: return null
        return Paths.get(basePath).resolve(targetPath).normalize()
    }

    fun resolveToPsiElement(loc: IndexedSourceLocation): PsiElement? {
        val fullPath = resolveNioPath(loc.file) ?: return null
        val lfs = LocalFileSystem.getInstance()
        val vf = lfs.findFileByNioFile(fullPath)
            ?: lfs.findFileByPath(fullPath.toString().replace('\\', '/'))
            ?: if (!com.intellij.openapi.application.ApplicationManager.getApplication().isReadAccessAllowed) {
                lfs.refreshAndFindFileByNioFile(fullPath)
            } else {
                null
            }
            ?: return null
        return resolveVirtualFilePosition(vf, (loc.line - 1).coerceAtLeast(0), 0)
    }

    fun resolveVirtualFilePosition(
        vf: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int = 0
    ): PsiElement? {
        val psiFile = PsiManager.getInstance(project).findFile(vf) ?: return null
        val doc = FileDocumentManager.getInstance().getDocument(vf) ?: return psiFile

        val targetLine = zeroBasedLine.coerceIn(0, (doc.lineCount - 1).coerceAtLeast(0))
        val lineStart = doc.getLineStartOffset(targetLine)
        val lineEnd = doc.getLineEndOffset(targetLine)
        val text = doc.charsSequence

        var offset = (lineStart + zeroBasedCharacter.coerceAtLeast(0)).coerceIn(lineStart, lineEnd)
        if (zeroBasedCharacter <= 0) {
            while (offset < lineEnd && text[offset].isWhitespace()) {
                offset++
            }
        } else if (offset >= lineEnd && lineEnd > lineStart) {
            offset = lineEnd - 1
        }
        return psiFile.findElementAt(offset) ?: psiFile
    }

    companion object {
        const val EMMY_SOURCE_TAG = "-- @emmy-source: "

        fun getInstance(project: Project): LuaSourceIndexService {
            return project.getService(LuaSourceIndexService::class.java)
        }
    }
}
