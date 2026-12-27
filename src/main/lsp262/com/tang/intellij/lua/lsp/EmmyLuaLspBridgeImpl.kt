package com.tang.intellij.lua.lsp

import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.LspClient
import com.intellij.platform.lsp.api.LspClientManager
import com.intellij.platform.lsp.api.LspServerState
import org.eclipse.lsp4j.DefinitionParams
import org.eclipse.lsp4j.Position
import java.net.URI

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

    private fun resolveUriToVirtualFile(client: LspClient, uri: String?): VirtualFile? {
        if (uri.isNullOrBlank()) return null
        client.descriptor.findFileByUri(uri)?.let { return it }
        return try {
            val parsed = URI(uri)
            if (parsed.scheme == "file" && !parsed.path.isNullOrBlank()) {
                LocalFileSystem.getInstance().findFileByPath(parsed.path)
            } else {
                null
            }
        } catch (_: Throwable) {
            null
        }
    }
}
