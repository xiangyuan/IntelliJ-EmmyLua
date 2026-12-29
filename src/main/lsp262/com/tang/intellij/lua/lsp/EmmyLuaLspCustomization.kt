package com.tang.intellij.lua.lsp

import com.intellij.openapi.editor.colors.TextAttributesKey
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.LspClient
import com.intellij.platform.lsp.api.customization.LspCodeActionsSupport
import com.intellij.platform.lsp.api.customization.LspCodeLensSupport
import com.intellij.platform.lsp.api.customization.LspCommandsSupport
import com.intellij.platform.lsp.api.customization.LspCompletionSupport
import com.intellij.platform.lsp.api.customization.LspCustomization
import com.intellij.platform.lsp.api.customization.LspDiagnosticsSupport
import com.intellij.platform.lsp.api.customization.LspFindReferencesCustomizer
import com.intellij.platform.lsp.api.customization.LspFindReferencesDisabled
import com.intellij.platform.lsp.api.customization.LspFormattingSupport
import com.intellij.platform.lsp.api.customization.LspInlayHintSupport
import com.intellij.platform.lsp.api.customization.LspSemanticTokensSupport
import com.intellij.platform.lsp.api.customization.LspSymbolKindCustomizer
import com.intellij.psi.PsiFile
import com.tang.intellij.lua.highlighting.LuaHighlightingData
import com.tang.intellij.lua.lang.LuaIcons
import org.eclipse.lsp4j.Command
import org.eclipse.lsp4j.CompletionItem
import org.eclipse.lsp4j.CompletionItemKind
import org.eclipse.lsp4j.CompletionItemTag
import org.eclipse.lsp4j.SymbolKind
import java.awt.event.MouseEvent
import javax.swing.Icon

open class EmmyLuaLspCustomization(protected val project: Project) : LspCustomization() {

    override val completionCustomizer = object : LspCompletionSupport() {
        override fun isTriggerCharacterRespected(charTyped: Char): Boolean {
            // Avoid firing full LSP completion storms on Space (` `) or punctuation like `(`, `[`, `#`
            return charTyped in setOf('.', ':', '@', '/', '\\', '"', '\'')
        }

        override fun shouldResolveCompletionItem(item: CompletionItem): Boolean {
            // Skip redundant `completionItem/resolve` RPC round-trips for keywords, snippets,
            // or auto-require items that already carry module detail in `labelDetails`.
            if (item.data == null) return false
            if (item.kind == CompletionItemKind.Keyword || item.kind == CompletionItemKind.Snippet) {
                return false
            }
            if (!item.detail.isNullOrBlank() || !item.labelDetails?.detail.isNullOrBlank()) {
                return false
            }
            return true
        }

        override fun getIcon(item: CompletionItem): Icon? {
            return when (item.kind) {
                CompletionItemKind.Class, CompletionItemKind.Interface, CompletionItemKind.Struct -> LuaIcons.CLASS
                CompletionItemKind.Method -> LuaIcons.CLASS_METHOD
                CompletionItemKind.Function -> LuaIcons.LOCAL_FUNCTION
                CompletionItemKind.Field, CompletionItemKind.Property -> LuaIcons.CLASS_FIELD
                CompletionItemKind.Variable -> LuaIcons.LOCAL_VAR
                CompletionItemKind.Module -> LuaIcons.FILE
                CompletionItemKind.Enum, CompletionItemKind.EnumMember -> LuaIcons.CLASS_FIELD
                else -> super.getIcon(item)
            }
        }

        override fun isStrikeout(item: CompletionItem): Boolean {
            if (item.tags?.contains(CompletionItemTag.Deprecated) == true) {
                return true
            }
            @Suppress("DEPRECATION")
            return item.deprecated == true || super.isStrikeout(item)
        }
    }

    override val symbolKindCustomizer = object : LspSymbolKindCustomizer() {
        override fun getIcon(kind: SymbolKind): Icon? {
            return when (kind) {
                SymbolKind.Class, SymbolKind.Interface, SymbolKind.Struct -> LuaIcons.CLASS
                SymbolKind.Method, SymbolKind.Constructor -> LuaIcons.CLASS_METHOD
                SymbolKind.Function -> LuaIcons.LOCAL_FUNCTION
                SymbolKind.Field, SymbolKind.Property, SymbolKind.Enum, SymbolKind.EnumMember -> LuaIcons.CLASS_FIELD
                SymbolKind.Variable, SymbolKind.Constant -> LuaIcons.LOCAL_VAR
                SymbolKind.Module, SymbolKind.Namespace, SymbolKind.File -> LuaIcons.FILE
                else -> super.getIcon(kind)
            }
        }
    }

    override val semanticTokensCustomizer = object : LspSemanticTokensSupport() {
        override fun shouldAskServerForSemanticTokens(psiFile: PsiFile): Boolean {
            return LuaAnalysisEngineMode.isLspActive(project) &&
                LuaAnalysisEngineMode.isLuaVirtualFile(psiFile.virtualFile)
        }

        override fun getTextAttributesKey(
            tokenType: String,
            modifiers: List<String>
        ): TextAttributesKey? {
            val isStatic = modifiers.contains("static")
            val isDefaultLib = modifiers.contains("defaultLibrary")
            val isGlobal = modifiers.contains("global")
            val isReadonly = modifiers.contains("readonly")
            val isDocumentation = modifiers.contains("documentation")

            if (isDocumentation) {
                return when (tokenType) {
                    "class", "type", "interface", "struct", "enum" -> LuaHighlightingData.CLASS_REFERENCE
                    "typeParameter" -> LuaHighlightingData.TYPE_ALIAS
                    "parameter", "property", "variable" -> LuaHighlightingData.DOC_COMMENT_TAG_VALUE
                    "keyword", "decorator", "modifier" -> LuaHighlightingData.DOC_COMMENT_TAG
                    else -> LuaHighlightingData.DOC_COMMENT
                }
            }

            return when (tokenType) {
                "namespace" -> LuaHighlightingData.CLASS_REFERENCE
                "class", "interface", "struct", "enum" -> LuaHighlightingData.CLASS_NAME
                "type", "typeParameter" -> LuaHighlightingData.TYPE_ALIAS
                "parameter" -> LuaHighlightingData.PARAMETER
                "property", "enumMember" -> LuaHighlightingData.FIELD
                "method" -> if (isStatic) LuaHighlightingData.STATIC_METHOD else LuaHighlightingData.INSTANCE_METHOD
                "function" -> when {
                    isDefaultLib -> LuaHighlightingData.STD_API
                    isGlobal || isStatic -> LuaHighlightingData.GLOBAL_FUNCTION
                    else -> LuaHighlightingData.LOCAL_FUNCTION
                }
                "variable" -> when {
                    isDefaultLib -> LuaHighlightingData.STD_API
                    isGlobal -> LuaHighlightingData.GLOBAL_VAR
                    isReadonly -> LuaHighlightingData.LOCAL_VAR
                    else -> LuaHighlightingData.LOCAL_VAR
                }
                "decorator", "macro" -> LuaHighlightingData.DOC_COMMENT_TAG
                "keyword", "modifier" -> LuaHighlightingData.KEYWORD
                "string" -> LuaHighlightingData.STRING
                "number" -> LuaHighlightingData.NUMBER
                "operator" -> LuaHighlightingData.OPERATORS
                "comment" -> LuaHighlightingData.LINE_COMMENT
                else -> null
            }
        }
    }

    override val inlayHintCustomizer = object : LspInlayHintSupport() {
        override fun shouldAskServerForInlayHints(file: VirtualFile): Boolean {
            return LuaAnalysisEngineMode.isLspActive(project) &&
                LuaLspSettings.instance.enableInlayHints &&
                LuaAnalysisEngineMode.isLuaVirtualFile(file)
        }
    }

    override val diagnosticsCustomizer = object : LspDiagnosticsSupport() {
        override fun shouldAskServerForDiagnostics(file: VirtualFile): Boolean {
            return LuaAnalysisEngineMode.isLspActive(project) &&
                LuaLspSettings.instance.enableDiagnostics &&
                LuaAnalysisEngineMode.isLuaVirtualFile(file)
        }
    }

    override val codeActionsCustomizer = object : LspCodeActionsSupport() {
        override val quickFixesSupport: Boolean = true
        override val intentionActionsSupport: Boolean = true
    }

    override val codeLensCustomizer = object : LspCodeLensSupport() {
        override fun shouldAskServerForCodeLenses(file: VirtualFile): Boolean {
            return LuaAnalysisEngineMode.isLspActive(project) &&
                LuaAnalysisEngineMode.isLuaVirtualFile(file)
        }

        override fun codeLensClicked(
            lspClient: LspClient,
            contextFile: VirtualFile,
            command: Command,
            mouseEvent: MouseEvent?
        ) {
            if (LuaLspCodeLensShowReferencesHelper.isShowReferencesCommand(command)) {
                LuaLspCodeLensShowReferencesHelper.showReferences(lspClient, contextFile, command, mouseEvent)
                return
            }
            super.codeLensClicked(lspClient, contextFile, command, mouseEvent)
        }
    }

    override val commandsCustomizer = object : LspCommandsSupport() {
        override fun executeCommand(lspClient: LspClient, contextFile: VirtualFile, command: Command) {
            if (LuaLspCodeLensShowReferencesHelper.isShowReferencesCommand(command)) {
                LuaLspCodeLensShowReferencesHelper.showReferences(lspClient, contextFile, command, null)
                return
            }
            super.executeCommand(lspClient, contextFile, command)
        }
    }

    // Find Usages / Show Usages / Cmd+Click on declarations are routed through our unified
    // LSP-backed LuaFindUsagesHandlerFactory so there is never a duplicate target chooser
    // and declaration clicks in PsiTargetVariant work seamlessly.
    override val findReferencesCustomizer: LspFindReferencesCustomizer = LspFindReferencesDisabled

    override val formattingCustomizer = object : LspFormattingSupport() {
        override fun shouldFormatThisFileExclusivelyByServer(
            file: VirtualFile,
            ideCanFormatThisFileItself: Boolean,
            serverExplicitlyWantsToFormatThisFile: Boolean
        ): Boolean {
            return LuaAnalysisEngineMode.isLspActive(project) &&
                LuaLspSettings.instance.enableRustFormatting &&
                LuaAnalysisEngineMode.isLuaVirtualFile(file)
        }
    }
}
