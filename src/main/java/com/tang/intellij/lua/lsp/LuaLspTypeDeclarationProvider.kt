package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.navigation.actions.TypeDeclarationProvider
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiWhiteSpace
import com.intellij.psi.util.PsiTreeUtil
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.psi.*

/**
 * Cross-language Go To Type Declaration (`Ctrl+Shift+B` / `Cmd+Shift+B`) backed by
 * `emmy_luals` `textDocument/typeDefinition`, transparently redirecting generated `.d.lua`
 * stubs straight into the real `.cs` / `.lua` / `.proto` / `.prefab` class definition.
 */
class LuaLspTypeDeclarationProvider : TypeDeclarationProvider {
    override fun getSymbolTypeDeclarations(symbol: PsiElement): Array<PsiElement>? {
        if (!symbol.isValid || symbol is PsiWhiteSpace) return null
        val psiFile = symbol.containingFile ?: return null
        val vFile = psiFile.virtualFile ?: return null
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vFile)) return null

        val project = symbol.project
        if (!LuaAnalysisEngineMode.isLspActive(project)) return null

        val doc = FileDocumentManager.getInstance().getDocument(vFile) ?: return null
        val anchor = (symbol as? com.intellij.psi.PsiNameIdentifierOwner)?.nameIdentifier ?: symbol
        val offset = anchor.textRange?.startOffset?.coerceIn(0, doc.textLength) ?: return null
        val line = doc.getLineNumber(offset)
        val col = offset - doc.getLineStartOffset(line)

        val lspTargets = LuaLspLifecycleBridge.instance.resolveTypeDefinitionViaLsp(
            project = project,
            file = vFile,
            zeroBasedLine = line,
            zeroBasedCharacter = col
        )
        if (lspTargets.isEmpty()) return null

        val sourceIndex = LuaSourceIndexService.getInstance(project)
        val resolved = mutableListOf<PsiElement>()
        for (target in lspTargets) {
            if (sourceIndex.isGeneratedStubFile(target.file)) {
                val realLoc = sourceIndex.extractEmmySourceMarker(target.file, target.zeroBasedLine)
                val realElem = realLoc?.let { sourceIndex.resolveToPsiElement(it) }
                if (realElem != null) {
                    resolved.add(liftToDeclaration(realElem))
                } else {
                    sourceIndex.resolveVirtualFilePosition(
                        target.file,
                        target.zeroBasedLine,
                        target.zeroBasedCharacter
                    )?.let { resolved.add(liftToDeclaration(it)) }
                }
            } else {
                sourceIndex.resolveVirtualFilePosition(
                    target.file,
                    target.zeroBasedLine,
                    target.zeroBasedCharacter
                )?.let { resolved.add(liftToDeclaration(it)) }
            }
        }

        return resolved.distinct().takeIf { it.isNotEmpty() }?.toTypedArray()
    }

    private fun liftToDeclaration(leaf: PsiElement): PsiElement {
        val decl = PsiTreeUtil.getParentOfType(
            leaf,
            LuaDocTagClass::class.java,
            LuaClassMethodDef::class.java,
            LuaFuncDef::class.java,
            LuaLocalFuncDef::class.java,
            LuaNameDef::class.java
        )
        return decl ?: leaf
    }
}
