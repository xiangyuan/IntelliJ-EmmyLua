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

import de.undercouch.gradle.tasks.download.Download
import org.apache.tools.ant.taskdefs.condition.Os
import org.jetbrains.intellij.platform.gradle.tasks.PrepareSandboxTask
import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import java.io.ByteArrayOutputStream

plugins {
    id("org.jetbrains.intellij.platform") version "2.10.0"
    id("org.jetbrains.kotlin.jvm").version("2.3.20")
    id("de.undercouch.download").version("5.3.0")
}

data class BuildData(
    val ideaSDKShortVersion: String,
    // https://www.jetbrains.com/intellij-repository/releases
    val ideaSDKVersion: String,
    val sinceBuild: String,
    val untilBuild: String,
    val archiveName: String = "IntelliJ-EmmyLua",
    val jvmTarget: String = "1.8",
    val targetCompatibilityLevel: JavaVersion = JavaVersion.VERSION_11,
    val explicitJavaDependency: Boolean = true,
    val bunch: String = ideaSDKShortVersion,
    // https://github.com/JetBrains/gradle-intellij-plugin/issues/403#issuecomment-542890849
    val instrumentCodeCompilerVersion: String = ideaSDKVersion,
    val jdkVersion: Int = 21,
    val explicitXDebuggerModules: Boolean = false,
    val supportsNativeLsp: Boolean = false
)

val buildDataList = listOf(
    BuildData(
        ideaSDKShortVersion = "2026.3",
        ideaSDKVersion = "2026.3",
        sinceBuild = "263",
        untilBuild = "263.*",
        bunch = "212",
        targetCompatibilityLevel = JavaVersion.VERSION_21,
        jvmTarget = "21",
        jdkVersion = 25,
        explicitXDebuggerModules = true,
        supportsNativeLsp = true
    ),
    BuildData(
        ideaSDKShortVersion = "2026.2",
        ideaSDKVersion = "2026.2",
        sinceBuild = "262",
        untilBuild = "262.*",
        bunch = "212",
        targetCompatibilityLevel = JavaVersion.VERSION_21,
        jvmTarget = "21",
        jdkVersion = 25,
        supportsNativeLsp = true
    ),
    BuildData(
        ideaSDKShortVersion = "2026.1",
        ideaSDKVersion = "261.22158.335",
        sinceBuild = "261",
        untilBuild = "261.*",
        bunch = "212",
        targetCompatibilityLevel = JavaVersion.VERSION_21,
        jvmTarget = "21",
        supportsNativeLsp = false
    )
)

val buildVersion = System.getProperty("IDEA_VER")
    ?: System.getenv("IDEA_VER")
    ?: buildDataList.first().ideaSDKShortVersion

val buildVersionData = buildDataList.find { it.ideaSDKShortVersion == buildVersion }!!

val emmyDebuggerVersion = "1.3.0"

val resDir = "src/main/resources"

val isWin = Os.isFamily(Os.FAMILY_WINDOWS)

val isCI = System.getenv("CI") != null

// CI
if (isCI) {
    version = System.getenv("CI_BUILD_VERSION")
    exec {
        executable = "git"
        args("config", "--global", "user.email", "love.tangzx@qq.com")
    }
    exec {
        executable = "git"
        args("config", "--global", "user.name", "tangzx")
    }
}

version = "${version}-IDEA${buildVersion}"

fun getRev(): String {
    val os = ByteArrayOutputStream()
    exec {
        executable = "git"
        args("rev-parse", "HEAD")
        standardOutput = os
    }
    return os.toString().substring(0, 7)
}

task("downloadEmmyDebugger", type = Download::class) {
    src(arrayOf(
        "https://github.com/EmmyLua/EmmyLuaDebugger/releases/download/${emmyDebuggerVersion}/darwin-arm64.zip",
        "https://github.com/EmmyLua/EmmyLuaDebugger/releases/download/${emmyDebuggerVersion}/darwin-x64.zip",
        "https://github.com/EmmyLua/EmmyLuaDebugger/releases/download/${emmyDebuggerVersion}/linux-x64.zip",
        "https://github.com/EmmyLua/EmmyLuaDebugger/releases/download/${emmyDebuggerVersion}/win32-x64.zip",
        "https://github.com/EmmyLua/EmmyLuaDebugger/releases/download/${emmyDebuggerVersion}/win32-x86.zip"
    ))

    dest("temp")
}

task("unzipEmmyDebugger", type = Copy::class) {
    dependsOn("downloadEmmyDebugger")
    from(zipTree("temp/win32-x86.zip")) {
        into("windows/x86")
    }
    from(zipTree("temp/win32-x64.zip")) {
        into("windows/x64")
    }
    from(zipTree("temp/darwin-x64.zip")) {
        into("mac/x64")
    }
    from(zipTree("temp/darwin-arm64.zip")) {
        into("mac/arm64")
    }
    from(zipTree("temp/linux-x64.zip")) {
        into("linux")
    }
    destinationDir = file("temp")
}

task("installEmmyDebugger", type = Copy::class) {
    dependsOn("unzipEmmyDebugger")
    from("temp/windows/x64/") {
        include("emmy_core.dll")
        into("debugger/emmy/windows/x64")
    }
    from("temp/windows/x86/") {
        include("emmy_core.dll")
        into("debugger/emmy/windows/x86")
    }
    from("temp/linux/") {
        include("emmy_core.so")
        into("debugger/emmy/linux")
    }
    from("temp/mac/x64") {
        include("emmy_core.dylib")
        into("debugger/emmy/mac/x64")
    }
    from("temp/mac/arm64") {
        include("emmy_core.dylib")
        into("debugger/emmy/mac/arm64")
    }
    destinationDir = file("src/main/resources")
}

project(":") {
    repositories {
        mavenCentral()
        intellijPlatform {
            defaultRepositories()
            marketplace()
        }
    }

    dependencies {
        implementation(fileTree(baseDir = "libs") { include("*.jar") })
        // IntelliJ Platform already bundles `intellij.libraries.gson`; using compileOnly prevents
        // dual-classloader Gson splits with `intellij.platform.lsp` (`lsp4j`).
        compileOnly("com.google.code.gson:gson:2.8.6")
        implementation("org.scala-sbt.ipcsocket:ipcsocket:1.3.0")
        implementation("org.luaj:luaj-jse:3.0.1")
        implementation("org.eclipse.mylyn.github:org.eclipse.egit.github.core:2.1.5") {
            exclude(group = "com.google.code.gson", module = "gson")
        }
        implementation("com.jgoodies:forms:1.2.1")
        intellijPlatform {
            intellijIdea(buildVersionData.ideaSDKShortVersion)
            bundledModule("intellij.spellchecker")
            if (buildVersionData.supportsNativeLsp) {
                bundledModule("intellij.platform.lsp")
            }
            if (buildVersionData.explicitXDebuggerModules) {
                bundledModule("intellij.platform.debugger")
                bundledModule("intellij.platform.debugger.impl.shared")
            }
        }
    }

    sourceSets {
        main {
            if (buildVersionData.supportsNativeLsp) {
                val lspVerDir = if (buildVersionData.sinceBuild >= "263") {
                    "src/main/lsp263"
                } else {
                    "src/main/lsp262only"
                }
                java.srcDirs("gen", "src/main/compat", "src/main/lsp262", lspVerDir)
            } else {
                java.srcDirs("gen", "src/main/compat")
            }
            resources.exclude("debugger/**")
            resources.exclude("std/**")
            resources.exclude("luals/**")
            if (!buildVersionData.supportsNativeLsp) {
                resources.exclude("META-INF/emmylua-lsp.xml")
            }
        }
    }

    java {
        sourceCompatibility = buildVersionData.targetCompatibilityLevel
        targetCompatibility = buildVersionData.targetCompatibilityLevel
        toolchain {
            languageVersion.set(JavaLanguageVersion.of(buildVersionData.jdkVersion))
        }
    }

    /*configure<JavaPluginConvention> {
        sourceCompatibility = buildVersionData.targetCompatibilityLevel
        targetCompatibility = buildVersionData.targetCompatibilityLevel
    }*/

    intellijPlatform {
        version = version
        sandboxContainer.set(layout.buildDirectory.dir("${buildVersionData.ideaSDKShortVersion}/idea-sandbox"))
    }

    task("bunch") {
        doLast {
            val rev = getRev()
            // reset
            exec {
                executable = "git"
                args("reset", "HEAD", "--hard")
            }
            // clean untracked files
            exec {
                executable = "git"
                args("clean", "-d", "-f")
            }
            // switch
            exec {
                executable = if (isWin) "bunch/bin/bunch.bat" else "bunch/bin/bunch"
                args("switch", ".", buildVersionData.bunch)
            }
            // reset to HEAD
            exec {
                executable = "git"
                args("reset", rev)
            }
        }
    }

    tasks {
        buildPlugin {
            dependsOn("bunch", "installEmmyDebugger")
            archiveBaseName.set(buildVersionData.archiveName)
            from(fileTree(resDir) { include("!!DONT_UNZIP_ME!!.txt") }) {
                into("/${project.name}")
            }
        }

        val syncUnityApiExporter by registering(Copy::class) {
            from("native/luals/unity/LuaApiExporter.cs")
            into("src/main/resources/unity")
        }

        processResources {
            dependsOn("installEmmyDebugger", syncUnityApiExporter)
        }

        compileKotlin {
            compilerOptions {
                jvmTarget.set(JvmTarget.fromTarget(buildVersionData.jvmTarget))
            }
        }

        patchPluginXml {
            dependsOn("installEmmyDebugger")
            sinceBuild.set(buildVersionData.sinceBuild)
            untilBuild.set(buildVersionData.untilBuild)
            if (!buildVersionData.supportsNativeLsp) {
                doLast {
                    val xmlFile = outputFile.get().asFile
                    if (xmlFile.exists()) {
                        val cleaned = xmlFile.readText(Charsets.UTF_8)
                            .replace(
                                Regex("""\s*<depends[^>]*config-file="emmylua-lsp\.xml"[^>]*>.*?</depends>"""),
                                ""
                            )
                        xmlFile.writeText(cleaned, Charsets.UTF_8)
                    }
                }
            }
        }

        publishPlugin {
            token.set(System.getenv("IDEA_PUBLISH_TOKEN"))
        }

        withType<PrepareSandboxTask> {
            doLast {
                copy {
                    from("src/main/resources/std")
                    into("$destinationDir/${pluginName.get()}/std")
                }
                copy {
                    from("src/main/resources/debugger")
                    into("$destinationDir/${pluginName.get()}/debugger")
                }
                if (file("src/main/resources/luals").exists()) {
                    copy {
                        from("src/main/resources/luals")
                        into("$destinationDir/${pluginName.get()}/luals")
                    }
                }
            }
        }
    }
}
