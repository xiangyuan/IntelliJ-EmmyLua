/*
 * Copyright (c) 2017. tangzx(love.tangzx@qq.com)
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package com.tang.intellij.lua.usages

import com.intellij.find.findUsages.FindUsagesHandler
import com.intellij.find.findUsages.FindUsagesHandlerFactory
import com.intellij.find.findUsages.FindUsagesOptions
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.application.ReadAction
import com.intellij.openapi.fileEditor.FileDocumentManager
import com.intellij.openapi.util.TextRange
import com.intellij.psi.PsiElement
import com.intellij.psi.PsiManager
import com.intellij.psi.PsiNameIdentifierOwner
import com.intellij.psi.PsiNamedElement
import com.intellij.psi.PsiReference
import com.intellij.psi.search.SearchScope
import com.intellij.psi.search.searches.ReferencesSearch
import com.intellij.usageView.UsageInfo
import com.intellij.util.MergeQuery
import com.intellij.util.Processor
import com.tang.intellij.lua.comment.psi.LuaDocClassNameRef
import com.tang.intellij.lua.comment.psi.LuaDocTagClass
import com.tang.intellij.lua.comment.psi.LuaDocTagField
import com.tang.intellij.lua.lsp.LuaAnalysisEngineMode
import com.tang.intellij.lua.lsp.LuaLspLifecycleBridge
import com.tang.intellij.lua.psi.*
import com.tang.intellij.lua.psi.search.LuaOverridenMethodsSearch
import com.tang.intellij.lua.psi.search.LuaOverridingMethodsSearch
import com.tang.intellij.lua.reference.LuaOverridingMethodReference
import com.tang.intellij.lua.search.SearchContext
import com.tang.intellij.lua.ty.ITyClass

class LuaFindUsagesHandlerFactory : FindUsagesHandlerFactory() {
    override fun createFindUsagesHandler(element: PsiElement, forHighlightUsages: Boolean): FindUsagesHandler? {
        if (LuaAnalysisEngineMode.isLspActive(element)) {
            if (isLspUsageTarget(element)) {
                return LuaLspFindUsagesHandler(element)
            }
            return null
        }
        if (element is LuaClassMethod)
            return FindMethodUsagesHandler(element)
        return null
    }

    override fun canFindUsages(element: PsiElement): Boolean {
        if (LuaAnalysisEngineMode.isLspActive(element)) {
            return isLspUsageTarget(element)
        }
        return element is LuaClassMethod
    }

    private fun isLspUsageTarget(element: PsiElement): Boolean {
        if (element !is PsiNamedElement && element !is LuaDocClassNameRef) return false
        val vFile = element.containingFile?.virtualFile ?: return false
        return LuaAnalysisEngineMode.isLuaVirtualFile(vFile)
    }
}

/**
 * Rust LSP-backed Find Usages handler covering Alt+F7, Cmd+Opt+F7 (Show Usages), and
 * Cmd+Click/Cmd+B on Lua declarations.
 */
private class LuaLspFindUsagesHandler(element: PsiElement) : FindUsagesHandler(element) {
    override fun getPrimaryElements(): Array<PsiElement> = arrayOf(psiElement)

    override fun findReferencesToHighlight(target: PsiElement, searchScope: SearchScope): MutableCollection<PsiReference> {
        return mutableListOf()
    }

    override fun processElementUsages(
        element: PsiElement,
        processor: Processor<in UsageInfo>,
        options: FindUsagesOptions
    ): Boolean {
        val targetInfo = ReadAction.compute<Triple<com.intellij.openapi.vfs.VirtualFile, Int, Int>?, RuntimeException> {
            if (!element.isValid) return@compute null
            val vFile = element.containingFile?.virtualFile ?: return@compute null
            val doc = FileDocumentManager.getInstance().getDocument(vFile) ?: return@compute null
            val anchor = (element as? PsiNameIdentifierOwner)?.nameIdentifier ?: element
            val offset = anchor.textRange?.startOffset?.coerceIn(0, doc.textLength) ?: return@compute null
            val line = doc.getLineNumber(offset)
            val col = offset - doc.getLineStartOffset(line)
            Triple(vFile, line, col)
        } ?: return true

        val (vFile, line, col) = targetInfo
        val isDeclaration = element is LuaClassMethodDef ||
            element is LuaFuncDef ||
            element is LuaLocalFuncDef ||
            element is LuaNameDef ||
            element is LuaParamNameDef ||
            element is LuaTableField ||
            element is LuaDocTagClass ||
            element is LuaDocTagField

        val refs = LuaLspLifecycleBridge.instance.findReferencesViaLsp(
            project = project,
            file = vFile,
            zeroBasedLine = line,
            zeroBasedCharacter = col,
            includeDeclaration = !isDeclaration
        )

        val methodNameForCsBridge = ReadAction.compute<String?, RuntimeException> {
            (element as? LuaClassMethodDef)?.name?.trim()?.takeIf { it.isNotEmpty() }
        }
        val csSites = if (methodNameForCsBridge != null) {
            com.tang.intellij.lua.lsp.LuaSourceIndexService.getInstance(project)
                .getCsCallbackSites(methodNameForCsBridge)
        } else {
            emptyList()
        }

        if (refs.isEmpty() && csSites.isEmpty()) return true

        return ReadAction.compute<Boolean, RuntimeException> {
            val psiManager = PsiManager.getInstance(project)
            val docManager = FileDocumentManager.getInstance()
            val sourceIndex = com.tang.intellij.lua.lsp.LuaSourceIndexService.getInstance(project)
            val originIsStub = sourceIndex.isGeneratedStubFile(vFile)
            for (loc in refs) {
                if (!loc.file.isValid) continue
                if (!originIsStub && sourceIndex.isGeneratedStubFile(loc.file)) continue
                if (isDeclaration && loc.file == vFile &&
                    line in loc.startLine..loc.endLine &&
                    (loc.startLine != loc.endLine || col in loc.startCharacter..loc.endCharacter)
                ) {
                    continue
                }
                val psiFile = psiManager.findFile(loc.file) ?: continue
                val doc = docManager.getDocument(loc.file) ?: continue
                if (doc.lineCount <= 0) continue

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
                if (startOffset > endOffset || startOffset < 0 || endOffset > doc.textLength) continue

                if (!processor.process(UsageInfo(psiFile, TextRange(startOffset, endOffset), false))) {
                    return@compute false
                }
            }

            // Also surface Unity C# -> Lua callback callers (`UILuaDialog.cs:260` -> `OnFinalize`)!
            for (site in csSites) {
                val csElem = sourceIndex.resolveToPsiElement(
                    com.tang.intellij.lua.lsp.IndexedSourceLocation(site.file, site.line, "cs_callback")
                ) ?: continue
                val csFile = csElem.containingFile ?: continue
                val csVf = csFile.virtualFile ?: continue
                val csDoc = docManager.getDocument(csVf) ?: continue
                if (csDoc.lineCount <= 0) continue
                val zeroLine = (site.line - 1).coerceIn(0, csDoc.lineCount - 1)
                val lineStart = csDoc.getLineStartOffset(zeroLine)
                val lineEnd = csDoc.getLineEndOffset(zeroLine)
                var rangeStart = lineStart
                var rangeEnd = lineEnd
                if (methodNameForCsBridge != null) {
                    val lineText = csDoc.charsSequence.subSequence(lineStart, lineEnd).toString()
                    val quotedIdx = lineText.indexOf("\"$methodNameForCsBridge\"")
                    if (quotedIdx >= 0) {
                        rangeStart = lineStart + quotedIdx + 1
                        rangeEnd = rangeStart + methodNameForCsBridge.length
                    }
                }
                if (rangeStart >= rangeEnd) {
                    rangeStart = lineStart
                    rangeEnd = (lineStart + 1).coerceAtMost(csDoc.textLength)
                }
                if (!processor.process(UsageInfo(csFile, TextRange(rangeStart, rangeEnd), false))) {
                    return@compute false
                }
            }
            true
        }
    }
}

/**
 * 查找方法的引用-》同时查找重写的子类方法
 */
class FindMethodUsagesHandler(val methodDef: LuaClassMethod) : FindUsagesHandler(methodDef) {
    override fun findReferencesToHighlight(target: PsiElement, searchScope: SearchScope): MutableCollection<PsiReference> {
        val collection = super.findReferencesToHighlight(target, searchScope)
        val query = MergeQuery(LuaOverridingMethodsSearch.search(methodDef), LuaOverridenMethodsSearch.search(methodDef))
        val psiFile = target.containingFile
        query.forEach {
            if (psiFile == it.containingFile)
                collection.add(LuaOverridingMethodReference(it, methodDef))
            collection.addAll(ReferencesSearch.search(it, searchScope).findAll())
        }
        return collection
    }

    override fun getPrimaryElements(): Array<PsiElement> {
        val arr: MutableList<PsiElement> = mutableListOf(methodDef)
        val ctx = SearchContext.get(psiElement.project)
        //base declarations
        val methodName = methodDef.name
        var parentType = methodDef.guessParentType(ctx) as? ITyClass
        while (methodName != null && parentType != null) {
            val superClass = parentType.getSuperClass(ctx) as? ITyClass
            if (superClass != null) {
                val superMethod = superClass.findMember(methodName, ctx)
                if (superMethod != null) arr.add(superMethod)
            }
            parentType = superClass
        }
        return arr.toTypedArray()
    }

    override fun processElementUsages(element: PsiElement, processor: Processor<in UsageInfo>, options: FindUsagesOptions): Boolean {
        if (super.processElementUsages(element, processor, options)) {
            ApplicationManager.getApplication().runReadAction {
                val query = MergeQuery(LuaOverridingMethodsSearch.search(methodDef), LuaOverridenMethodsSearch.search(methodDef))
                query.forEach {
                    val identifier = it.nameIdentifier
                    if (identifier != null)
                        processor.process(UsageInfo(identifier))

                    ReferencesSearch.search(it, options.searchScope).forEach { ref ->
                        processor.process(UsageInfo(ref.element))
                    }
                }
            }
        }
        return true
    }
}
