import java.util.Properties

// MicWeave Android 壳：应用模块。
//
// Rust 侧通过 `cargo ndk` 交叉编译 micweave-ffi（cdylib）到 jniLibs，
// JNI 桥（cpp/micweave_jni.cpp）只做类型转换，业务逻辑全部在 Rust 引擎里。
//
// 构建前提（详见 docs/platform-matrix.md 的 Android 一节）：
//   1. ANDROID_HOME 指向 SDK，ANDROID_NDK_HOME 指向 NDK 27.0.12077973；
//   2. JAVA_HOME 指向 JDK 17（AGP 8.5 不支持 JDK 21+）；
//   3. cargo install cargo-ndk，并已编译 libopus.a 到 prebuilt/opus/<abi>/；
//   4. 发布签名参数放在 local.properties（不入库）：MICWEAVE_KEYSTORE 等四项。
plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// local.properties 优先，其次读同名环境变量；两者都没有时 release 变体退回调试证书签名。
val localProperties = Properties().apply {
    val file = rootProject.file("local.properties")
    if (file.exists()) {
        file.inputStream().use { load(it) }
    }
}

fun signingValue(key: String): String? =
    localProperties.getProperty(key) ?: System.getenv(key)

val releaseKeystore = signingValue("MICWEAVE_KEYSTORE")
val releaseStorePassword = signingValue("MICWEAVE_KEYSTORE_PASSWORD")
val releaseKeyAlias = signingValue("MICWEAVE_KEY_ALIAS")
val releaseKeyPassword = signingValue("MICWEAVE_KEY_PASSWORD")
val hasReleaseSigning = listOf(
    releaseKeystore,
    releaseStorePassword,
    releaseKeyAlias,
    releaseKeyPassword,
).all { !it.isNullOrBlank() }

android {
    namespace = "dev.micweave"
    compileSdk = 34
    ndkVersion = "27.0.12077973"

    defaultConfig {
        applicationId = "dev.micweave"
        minSdk = 26
        targetSdk = 34
        versionCode = 2
        versionName = "0.2.0"

        ndk {
            abiFilters += listOf("arm64-v8a", "armeabi-v7a")
        }
        externalNativeBuild {
            cmake {
                arguments += listOf("-DANDROID_STL=c++_shared")
            }
        }
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    signingConfigs {
        if (hasReleaseSigning) {
            create("release") {
                storeFile = file(releaseKeystore!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // release 变体必须带证书，否则 `adb install` 会报「未包含任何证书」。
            // 有自备 keystore 就用它；没有则退回 AGP 自动生成的调试证书
            // （~/.android/debug.keystore），保证本地/CI 产物可直接安装。
            // 上架前必须提供自己的 keystore，见 docs/platform-matrix.md 5.4。
            signingConfig = if (hasReleaseSigning) {
                signingConfigs.getByName("release")
            } else {
                logger.lifecycle(
                    "MicWeave: 未提供发布签名（MICWEAVE_KEYSTORE 等四项），release APK 将使用调试证书签名",
                )
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }

    packaging {
        // Rust cdylib 已经是 strip 过的，禁止 AGP 再动它（避免二次 strip 失败）。
        jniLibs.useLegacyPackaging = false
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.7.0")
}

// 用 cargo-ndk 把 Rust 引擎编译进 jniLibs。逐 ABI 调用，因为 audiopus_sys 的
// build.rs 在交叉编译时读不到目标平台的 opus，需要 LIBOPUS_LIB_DIR 指向我们用
// NDK 编译好的静态库（mobile/android/prebuilt/opus/<abi>/libopus.a）。
val workspaceRoot = rootProject.projectDir.resolve("../..")
val opusPrebuilt = rootProject.projectDir.resolve("prebuilt/opus")
val androidAbis = listOf("arm64-v8a", "armeabi-v7a")

val cargoNdkTasks = androidAbis.map { abi ->
    tasks.register<Exec>("cargoNdk-$abi") {
        workingDir = workspaceRoot
        environment("LIBOPUS_LIB_DIR", opusPrebuilt.resolve(abi).absolutePath)
        commandLine(
            "cargo", "ndk",
            "-t", abi,
            "-o", "mobile/android/app/src/main/jniLibs",
            "build", "--release", "-p", "micweave-ffi",
        )
        outputs.file("mobile/android/app/src/main/jniLibs/$abi/libmicweave_ffi.so")
        // 声明 Rust 源码为输入，否则改了引擎代码 gradle 仍认为 .so 是最新的。
        inputs.dir(workspaceRoot.resolve("crates"))
        inputs.files(
            workspaceRoot.resolve("Cargo.toml"),
            workspaceRoot.resolve("Cargo.lock"),
        )
    }
}

// CMake 需要已经存在的 libmicweave_ffi.so，所以配置/构建 native 的任务都要排在 cargo 之后。
tasks.matching {
    it.name.startsWith("preBuild") ||
        it.name.startsWith("merge") ||
        it.name.startsWith("configureCMake") ||
        it.name.startsWith("buildCMake") ||
        it.name.startsWith("externalNativeBuild")
}.configureEach {
    dependsOn(cargoNdkTasks)
}
