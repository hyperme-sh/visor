import javax.inject.Inject
import org.gradle.api.tasks.bundling.AbstractArchiveTask

buildscript {
    repositories { google(); mavenCentral() }
    dependencies { classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.21") }
}

dependencyLocking { lockAllConfigurations() }

plugins {
    id("com.android.library") version "9.5.3"
}

abstract class StageMobileFiles : DefaultTask() {
    @get:InputFiles
    @get:PathSensitive(PathSensitivity.RELATIVE)
    abstract val inputFiles: ConfigurableFileCollection

    @get:Input
    abstract val destinationPrefix: Property<String>

    @get:OutputDirectory
    abstract val outputDirectory: DirectoryProperty

    @get:Inject
    abstract val fileSystemOperations: FileSystemOperations

    @TaskAction
    fun stage() {
        fileSystemOperations.sync {
            into(outputDirectory)
            from(inputFiles) { into(destinationPrefix.get()) }
        }
    }
}

val bindings = providers.environmentVariable("VISOR_MOBILE_BINDINGS").get()
val nativeLibrary = providers.environmentVariable("VISOR_MOBILE_ANDROID_LIB").get()

android {
    namespace = "sh.hyperme.visor.mobile"
    compileSdk = 35
    defaultConfig {
        minSdk = 28
        consumerProguardFiles("consumer-rules.pro")
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    buildTypes { getByName("release") { isMinifyEnabled = false } }
    packaging { jniLibs.keepDebugSymbols += "**/libhypermesh_visor_mobile.so" }
}
dependencies { api("net.java.dev.jna:jna:5.19.1@aar") }
androidComponents.onVariants { variant ->
    val variantName = variant.name.replaceFirstChar { it.uppercaseChar() }
    val stageSources = tasks.register<StageMobileFiles>("stage${variantName}MobileSources") {
        inputFiles.from("../AndroidSessionStore.kt", "../EncryptedSessionStore.kt")
        inputFiles.from("$bindings/uniffi/hypermesh_visor_mobile/hypermesh_visor_mobile.kt")
        destinationPrefix.set("")
    }
    val stageNative = tasks.register<StageMobileFiles>("stage${variantName}MobileNativeLibrary") {
        inputFiles.from(nativeLibrary)
        destinationPrefix.set("arm64-v8a")
    }
    requireNotNull(variant.sources.kotlin).addGeneratedSourceDirectory(stageSources, StageMobileFiles::outputDirectory)
    requireNotNull(variant.sources.jniLibs).addGeneratedSourceDirectory(stageNative, StageMobileFiles::outputDirectory)
}
tasks.withType<AbstractArchiveTask>().configureEach {
    isPreserveFileTimestamps = false
    isReproducibleFileOrder = true
}
