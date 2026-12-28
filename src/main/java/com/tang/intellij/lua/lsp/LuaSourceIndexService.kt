package com.tang.intellij.lua.lsp

import com.google.gson.Gson
import com.google.gson.annotations.SerializedName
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

data class IndexedSourceLocation(
    val file: String = "",
    val line: Int = 1,
    val kind: String = "",
    val owner: String? = null
)

data class PrefabClassLinkData(
    val file: String = "",
    val line: Int = 1,
    val prefabName: String = "",
    val outletCount: Int = 0,
    val sampleOutlets: List<String> = emptyList()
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
    val classPrefabs: Map<String, List<PrefabClassLinkData>> = emptyMap()
)

@Service(Service.Level.PROJECT)
class LuaSourceIndexService(private val project: Project) {
    private val log = Logger.getInstance(LuaSourceIndexService::class.java)
    private val gson = Gson()

    @Volatile
    private var cachedMtime: Long = -1L

    @Volatile
    private var cachedData: SourceIndexData = SourceIndexData()

    fun getIndex(): SourceIndexData {
        val basePath = project.basePath ?: return SourceIndexData()
        val indexPath = Paths.get(basePath, ".emmy", "generated", "source_index.json")
        if (!Files.isRegularFile(indexPath)) {
            return SourceIndexData()
        }
        return try {
            val mtime = Files.getLastModifiedTime(indexPath).toMillis()
            if (mtime != cachedMtime) {
                val json = Files.readString(indexPath, StandardCharsets.UTF_8)
                val parsed = gson.fromJson(json, SourceIndexData::class.java) ?: SourceIndexData()
                cachedData = parsed
                cachedMtime = mtime
            }
            cachedData
        } catch (t: Throwable) {
            log.warn("Failed to load .emmy/generated/source_index.json", t)
            cachedData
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

    fun resolveToPsiElement(loc: IndexedSourceLocation): PsiElement? {
        val basePath = project.basePath ?: return null
        val targetPath = Paths.get(loc.file)
        val fullPath: Path = if (targetPath.isAbsolute) {
            targetPath.normalize()
        } else {
            Paths.get(basePath).resolve(targetPath).normalize()
        }
        val lfs = LocalFileSystem.getInstance()
        val vf = lfs.findFileByNioFile(fullPath)
            ?: lfs.findFileByPath(fullPath.toString().replace('\\', '/'))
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
