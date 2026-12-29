package com.tang.intellij.lua.lsp

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.LspClient
import com.intellij.platform.lsp.api.LspClientManager
import com.intellij.platform.lsp.api.LspServerState
import org.eclipse.lsp4j.DefinitionParams
import org.eclipse.lsp4j.HoverParams
import org.eclipse.lsp4j.Position
import org.eclipse.lsp4j.ReferenceContext
import org.eclipse.lsp4j.ReferenceParams
import org.eclipse.lsp4j.TypeDefinitionParams
import org.eclipse.lsp4j.WorkspaceSymbolParams
import java.net.URI
import java.nio.file.Paths

class EmmyLuaLspBridgeImpl : LuaLspLifecycleBridge {
    private val log = Logger.getInstance(EmmyLuaLspBridgeImpl::class.java)

    override fun isNativeLspAvailable(): Boolean = true

    override fun isRunning(project: Project): Boolean {
        if (project.isDisposed) return false
        return LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .any { it.state == LspServerState.Running }
    }

    override fun startIfNeeded(project: Project) {
        if (project.isDisposed) return
        LspClientManager.getInstance(project)
            .startClientsIfNeeded(EmmyLuaLspIntegrationProvider::class.java)
    }

    override fun restart(project: Project) {
        if (project.isDisposed) return
        LspClientManager.getInstance(project)
            .stopAndRestartClientsIfNeeded(EmmyLuaLspIntegrationProvider::class.java)
    }

    override fun stop(project: Project) {
        if (project.isDisposed) return
        LspClientManager.getInstance(project)
            .stopClients(EmmyLuaLspIntegrationProvider::class.java)
    }

    override fun resolveDefinitionViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): List<LspTargetLocation> {
        if (project.isDisposed) return emptyList()
        val clients = LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .filter { it.state == LspServerState.Running }
        if (clients.isEmpty()) return emptyList()

        val results = mutableListOf<LspTargetLocation>()
        for (client in clients) {
            try {
                val docId = client.getDocumentIdentifier(file)
                val params = DefinitionParams(docId, Position(zeroBasedLine, zeroBasedCharacter))
                val response = client.sendRequestSync(2000) { server ->
                    server.textDocumentService.definition(params)
                } ?: continue

                if (response.isLeft) {
                    for (loc in response.left.orEmpty()) {
                        val vf = resolveUriToVirtualFile(client, loc.uri) ?: continue
                        val startPos = loc.range?.start
                        results.add(
                            LspTargetLocation(
                                file = vf,
                                zeroBasedLine = startPos?.line ?: 0,
                                zeroBasedCharacter = startPos?.character ?: 0
                            )
                        )
                    }
                } else if (response.isRight) {
                    for (link in response.right.orEmpty()) {
                        val vf = resolveUriToVirtualFile(client, link.targetUri) ?: continue
                        val startPos = link.targetSelectionRange?.start ?: link.targetRange?.start
                        results.add(
                            LspTargetLocation(
                                file = vf,
                                zeroBasedLine = startPos?.line ?: 0,
                                zeroBasedCharacter = startPos?.character ?: 0
                            )
                        )
                    }
                }
            } catch (t: Throwable) {
                log.debug("LSP definition request failed for ${file.path}:$zeroBasedLine:$zeroBasedCharacter", t)
            }
        }
        return results
    }

    override fun resolveTypeDefinitionViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): List<LspTargetLocation> {
        if (project.isDisposed) return emptyList()
        val clients = LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .filter { it.state == LspServerState.Running }
        if (clients.isEmpty()) return emptyList()

        val results = mutableListOf<LspTargetLocation>()
        for (client in clients) {
            try {
                val docId = client.getDocumentIdentifier(file)
                val params = TypeDefinitionParams(docId, Position(zeroBasedLine, zeroBasedCharacter))
                val response = client.sendRequestSync(2000) { server ->
                    server.textDocumentService.typeDefinition(params)
                } ?: continue

                if (response.isLeft) {
                    for (loc in response.left.orEmpty()) {
                        val vf = resolveUriToVirtualFile(client, loc.uri) ?: continue
                        val startPos = loc.range?.start
                        results.add(
                            LspTargetLocation(
                                file = vf,
                                zeroBasedLine = startPos?.line ?: 0,
                                zeroBasedCharacter = startPos?.character ?: 0
                            )
                        )
                    }
                } else if (response.isRight) {
                    for (link in response.right.orEmpty()) {
                        val vf = resolveUriToVirtualFile(client, link.targetUri) ?: continue
                        val startPos = link.targetSelectionRange?.start ?: link.targetRange?.start
                        results.add(
                            LspTargetLocation(
                                file = vf,
                                zeroBasedLine = startPos?.line ?: 0,
                                zeroBasedCharacter = startPos?.character ?: 0
                            )
                        )
                    }
                }
            } catch (t: Throwable) {
                log.debug("LSP typeDefinition request failed for ${file.path}:$zeroBasedLine:$zeroBasedCharacter", t)
            }
        }
        return results
    }

    override fun resolveHoverViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): String? {
        if (project.isDisposed) return null
        val clients = LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .filter { it.state == LspServerState.Running }
        if (clients.isEmpty()) return null

        for (client in clients) {
            try {
                val docId = client.getDocumentIdentifier(file)
                val params = HoverParams(docId, Position(zeroBasedLine, zeroBasedCharacter))
                val hover = client.sendRequestSync(2000) { server ->
                    server.textDocumentService.hover(params)
                } ?: continue

                val contents = hover.contents ?: continue
                val text = when {
                    contents.isRight -> contents.right?.value
                    contents.isLeft -> contents.left.orEmpty().mapNotNull { item ->
                        when {
                            item.isLeft -> item.left
                            item.isRight -> item.right?.value
                            else -> null
                        }
                    }.joinToString("\n")
                    else -> null
                }
                if (!text.isNullOrBlank()) {
                    return text
                }
            } catch (t: Throwable) {
                log.debug("LSP hover request failed for ${file.path}:$zeroBasedLine:$zeroBasedCharacter", t)
            }
        }
        return null
    }

    override fun resolveWorkspaceSymbolViaLsp(
        project: Project,
        query: String
    ): List<LspTargetLocation> {
        if (project.isDisposed || query.isBlank()) return emptyList()
        val clients = LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .filter { it.state == LspServerState.Running }
        if (clients.isEmpty()) return emptyList()

        val exactMatches = mutableListOf<LspTargetLocation>()
        val suffixMatches = mutableListOf<LspTargetLocation>()
        val queryShort = query.substringAfterLast('.')
        for (client in clients) {
            try {
                val params = WorkspaceSymbolParams(query)
                val response = client.sendRequestSync(2000) { server ->
                    server.workspaceService.symbol(params)
                } ?: continue

                if (response.isLeft) {
                    for (sym in response.left.orEmpty()) {
                        val name = sym.name.orEmpty()
                        val loc = sym.location ?: continue
                        val vf = resolveUriToVirtualFile(client, loc.uri) ?: continue
                        val startPos = loc.range?.start
                        val target = LspTargetLocation(
                            file = vf,
                            zeroBasedLine = startPos?.line ?: 0,
                            zeroBasedCharacter = startPos?.character ?: 0
                        )
                        when {
                            name == query || name == "CS.$query" || name.removePrefix("CS.") == query ->
                                exactMatches.add(target)
                            name == queryShort || name.endsWith(".$queryShort") ->
                                suffixMatches.add(target)
                        }
                    }
                } else if (response.isRight) {
                    for (sym in response.right.orEmpty()) {
                        val name = sym.name.orEmpty()
                        val locEither = sym.location ?: continue
                        val uri = if (locEither.isLeft) locEither.left?.uri else locEither.right?.uri
                        val startPos = if (locEither.isLeft) locEither.left?.range?.start else null
                        val vf = resolveUriToVirtualFile(client, uri) ?: continue
                        val target = LspTargetLocation(
                            file = vf,
                            zeroBasedLine = startPos?.line ?: 0,
                            zeroBasedCharacter = startPos?.character ?: 0
                        )
                        when {
                            name == query || name == "CS.$query" || name.removePrefix("CS.") == query ->
                                exactMatches.add(target)
                            name == queryShort || name.endsWith(".$queryShort") ->
                                suffixMatches.add(target)
                        }
                    }
                }
            } catch (t: Throwable) {
                log.debug("LSP workspace/symbol request failed for query '$query'", t)
            }
        }
        return if (exactMatches.isNotEmpty()) exactMatches else suffixMatches.take(6)
    }

    override fun findReferencesViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int,
        includeDeclaration: Boolean
    ): List<LspReferenceLocation> {
        if (project.isDisposed) return emptyList()
        val clients = LspClientManager.getInstance(project)
            .getClients(EmmyLuaLspIntegrationProvider::class.java)
            .filter { it.state == LspServerState.Running }
        if (clients.isEmpty()) return emptyList()

        val seen = LinkedHashSet<String>()
        val results = mutableListOf<LspReferenceLocation>()
        for (client in clients) {
            try {
                val docId = client.getDocumentIdentifier(file)
                val params = ReferenceParams(
                    docId,
                    Position(zeroBasedLine, zeroBasedCharacter),
                    ReferenceContext(includeDeclaration)
                )
                val locations = client.sendRequestSync(15_000) { server ->
                    server.textDocumentService.references(params)
                } ?: continue

                for (loc in locations) {
                    val vf = resolveUriToVirtualFile(client, loc.uri) ?: continue
                    val start = loc.range?.start ?: Position(0, 0)
                    val end = loc.range?.end ?: start
                    val key = "${vf.path}:${start.line}:${start.character}:${end.line}:${end.character}"
                    if (seen.add(key)) {
                        results.add(
                            LspReferenceLocation(
                                file = vf,
                                startLine = start.line,
                                startCharacter = start.character,
                                endLine = end.line,
                                endCharacter = end.character
                            )
                        )
                    }
                }
            } catch (t: Throwable) {
                log.debug("LSP references request failed for ${file.path}:$zeroBasedLine:$zeroBasedCharacter", t)
            }
        }
        return results
    }

    private fun resolveUriToVirtualFile(client: LspClient, uri: String?): VirtualFile? {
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
}
