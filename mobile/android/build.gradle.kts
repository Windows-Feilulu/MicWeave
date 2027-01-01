// MicWeave Android 壳：顶层构建脚本。
//
// 版本选择（2027-01 核对）：
//   * Gradle 9.9.4（当前稳定版，见 gradle/wrapper/gradle-wrapper.properties）；
//   * AGP 9.5.3（当前稳定版；最低要求 Gradle 9.6.0 / JDK 17 / Build Tools 36.0.0）；
//   * Kotlin 用 AGP 9 的内置 Kotlin 支持，不再显式应用 org.jetbrains.kotlin.android
//     （AGP 9 起内置并默认启用，显式再应用属于已废弃用法）。
plugins {
    id("com.android.application") version "9.5.3" apply false
}
