import org.gradle.api.artifacts.component.ModuleComponentIdentifier
import org.gradle.api.artifacts.result.ResolvedComponentResult
import org.gradle.api.artifacts.result.ResolvedDependencyResult

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

val supportedAbis = setOf("arm64-v8a", "x86_64")
val selectedAbi = providers.gradleProperty("omniAbi").orNull
require(selectedAbi == null || selectedAbi in supportedAbis) { "Unsupported omniAbi: $selectedAbi" }

android {
    namespace = "org.omni.android"
    compileSdk = 36
    buildToolsVersion = "36.0.0"
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "org.omni.android"
        minSdk = 29
        targetSdk = 36
        versionCode = 1
        versionName = "0.3.0-alpha"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        ndk { abiFilters += selectedAbi?.let { setOf(it) } ?: supportedAbis }
    }

    buildTypes {
        debug {
            applicationIdSuffix = ".debug"
            externalNativeBuild.cmake.arguments += "-DOMNI_NATIVE_SOURCE=main"
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            externalNativeBuild.cmake.arguments += "-DOMNI_NATIVE_SOURCE=release"
        }
        create("preview") {
            initWith(getByName("release"))
            applicationIdSuffix = ".preview"
            signingConfig = signingConfigs.getByName("debug")
            matchingFallbacks += "release"
        }
    }
    // Never package a developer Rust library in an optimised APK.
    sourceSets["main"].jniLibs.setSrcDirs(emptyList<String>())
    sourceSets["debug"].jniLibs.srcDir("src/main/jniLibs")
    sourceSets["preview"].jniLibs.srcDir("src/release/jniLibs")
    // Third-party notices, written by scripts/generate-third-party-notices.ps1 -Platform android.
    sourceSets["debug"].assets.srcDir("src/release/assets")
    sourceSets["preview"].assets.srcDir("src/release/assets")
    buildFeatures {
        buildConfig = true
        compose = true
        aidl = true
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }
}

/** The desktop app's translations with the phone's own (src/main/strings) beside them, as assets. */
abstract class CopyStrings : DefaultTask() {
    @get:InputDirectory @get:PathSensitive(PathSensitivity.RELATIVE) abstract val desktop: DirectoryProperty
    @get:InputDirectory @get:PathSensitive(PathSensitivity.RELATIVE) abstract val phone: DirectoryProperty
    @get:OutputDirectory abstract val output: DirectoryProperty

    @TaskAction fun copy() {
        val to = output.get().dir("strings").asFile
        to.deleteRecursively()
        to.mkdirs()
        for (language in listOf("en", "de")) {
            desktop.file("$language.json").get().asFile.copyTo(to.resolve("$language.json"))
            phone.file("$language.json").get().asFile.copyTo(to.resolve("phone.$language.json"))
        }
    }
}
val strings = tasks.register<CopyStrings>("copyStrings") {
    desktop.set(file("../../windows-app/src/Omni.Windows.App/Assets/Strings"))
    phone.set(file("src/main/strings"))
}

/** The desktop app's call sounds, as assets. */
abstract class CopySounds : DefaultTask() {
    @get:InputDirectory @get:PathSensitive(PathSensitivity.RELATIVE) abstract val desktop: DirectoryProperty
    @get:OutputDirectory abstract val output: DirectoryProperty

    @TaskAction fun copy() {
        val to = output.get().dir("sounds").asFile
        to.deleteRecursively()
        to.mkdirs()
        desktop.get().asFile.listFiles { file -> !file.name.startsWith("message-") }!!.forEach { it.copyTo(to.resolve(it.name)) }
    }
}
val sounds = tasks.register<CopySounds>("copySounds") {
    desktop.set(file("../../windows-app/src/Omni.Windows.App/Assets/Sounds"))
}
androidComponents.onVariants {
    it.sources.assets?.addGeneratedSourceDirectory(strings, CopyStrings::output)
    it.sources.assets?.addGeneratedSourceDirectory(sounds, CopySounds::output)
}

kotlin {
    compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) }
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2025.10.01"))
    implementation("androidx.activity:activity-compose:1.11.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.9.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.9.4")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.compose.material3:material3")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    implementation("androidx.core:core-telecom:1.0.0")
    implementation("androidx.media3:media3-exoplayer:1.8.0")
    val camera = "1.5.1"
    implementation("androidx.camera:camera-camera2:$camera")
    implementation("androidx.camera:camera-lifecycle:$camera")
    implementation("androidx.camera:camera-video:$camera")
    implementation("androidx.camera:camera-view:$camera")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
}

/** The libraries of the released app, one `group:name:version` a line, into the file named by -PomniLibraries. */
tasks.register("listLibraries") {
    val libraries = configurations.named("releaseRuntimeClasspath").flatMap { it.incoming.resolutionResult.rootComponent }.map { root ->
        val seen = linkedSetOf<ResolvedComponentResult>()
        fun walk(component: ResolvedComponentResult) {
            if (seen.add(component)) component.dependencies.filterIsInstance<ResolvedDependencyResult>().filter { !it.isConstraint }.forEach { walk(it.selected) }
        }
        walk(root)
        seen.mapNotNull { it.id as? ModuleComponentIdentifier }.map { "${it.group}:${it.module}:${it.version}" }.sorted()
    }
    val output = providers.gradleProperty("omniLibraries")
    doLast { File(output.get()).writeText(libraries.get().joinToString("\n", postfix = "\n")) }
}

/** An app for people carries the notices of what is inside it. */
tasks.matching { it.name == "mergeReleaseAssets" || it.name == "mergePreviewAssets" }.configureEach {
    val notices = file("src/release/assets/THIRD_PARTY_NOTICES.txt")
    doFirst { check(notices.exists()) { "No third-party notices: run scripts/generate-third-party-notices.ps1 -Platform android" } }
}
