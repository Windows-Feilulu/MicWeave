// MicWeave Android 壳：Gradle 配置。
// 构建前需要安装 cargo-ndk 并准备 NDK：`cargo install cargo-ndk`。
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "MicWeave"
include(":app")
