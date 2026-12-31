// MicWeave Android JNI 桥。
//
// 这一层**只做类型转换**：把 Kotlin 的 String/Long 映射到 micweave-ffi 的 C ABI，
// 不包含任何音频或网络逻辑。所有返回字符串由 Rust 分配，必须用
// micweave_string_free 释放，否则泄漏。
#include <jni.h>

#include <string>

extern "C" {
// micweave-ffi 的 C ABI（见 crates/micweave-ffi/src/lib.rs）。
char *micweave_version(void);
char *micweave_devices_json(void);
char *micweave_platform_report_json(void);
void micweave_string_free(char *text);
void *micweave_session_create(const char *config_toml, const char *status_path,
                              int synthetic, char **out_error);
int micweave_session_start(void *session);
int micweave_session_is_running(void *session);
char *micweave_session_last_error(void *session);
char *micweave_session_status_json(void *session);
int micweave_session_set_capture(void *session, int enabled);
int micweave_session_set_forward(void *session, const char *from, const char *to, int enabled);
int micweave_session_start_link_test(void *session, const char *label, unsigned packets,
                                     unsigned packets_per_sec, unsigned payload_bytes);
char *micweave_session_export_diagnostics(void *session, const char *dir);
void micweave_set_data_dir(const char *dir);
void micweave_session_stop(void *session);
void micweave_session_destroy(void *session);
int micweave_android_init_audio(void *java_vm, void *context);
}

namespace {

// 接管 Rust 返回的 C 字符串并释放。
std::string take(char *text) {
    std::string out = text != nullptr ? text : "";
    if (text != nullptr) {
        micweave_string_free(text);
    }
    return out;
}

jstring to_jstring(JNIEnv *env, const std::string &text) {
    return env->NewStringUTF(text.c_str());
}

std::string from_jstring(JNIEnv *env, jstring text) {
    if (text == nullptr) {
        return std::string();
    }
    const char *chars = env->GetStringUTFChars(text, nullptr);
    std::string out = chars != nullptr ? chars : "";
    if (chars != nullptr) {
        env->ReleaseStringUTFChars(text, chars);
    }
    return out;
}

}  // namespace

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_version(JNIEnv *env, jclass) {
    return to_jstring(env, take(micweave_version()));
}

extern "C" JNIEXPORT void JNICALL
Java_dev_micweave_MicWeaveBridge_setDataDir(JNIEnv *env, jclass, jstring dir) {
    const char *dir_utf = (dir == nullptr) ? nullptr : env->GetStringUTFChars(dir, nullptr);
    micweave_set_data_dir(dir_utf);
    if (dir_utf != nullptr) {
        env->ReleaseStringUTFChars(dir, dir_utf);
    }
}

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_devicesJson(JNIEnv *env, jclass) {
    return to_jstring(env, take(micweave_devices_json()));
}

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_platformReportJson(JNIEnv *env, jclass) {
    return to_jstring(env, take(micweave_platform_report_json()));
}

// 把 JavaVM 与 Application Context 交给 Rust（ndk-context 保存后，CPAL 的 oboe/AAudio
// 后端才能创建流）。Context 转成全局引用并故意不释放：ndk-context 在进程生命周期内持有它。
extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_initAudio(JNIEnv *env, jclass, jobject context) {
    JavaVM *vm = nullptr;
    if (context == nullptr || env->GetJavaVM(&vm) != JNI_OK || vm == nullptr) {
        return JNI_FALSE;
    }
    jobject global = env->NewGlobalRef(context);
    if (global == nullptr) {
        return JNI_FALSE;
    }
    const int rc = micweave_android_init_audio(reinterpret_cast<void *>(vm),
                                               reinterpret_cast<void *>(global));
    if (rc != 0) {
        env->DeleteGlobalRef(global);
        return JNI_FALSE;
    }
    return JNI_TRUE;
}

extern "C" JNIEXPORT jlong JNICALL
Java_dev_micweave_MicWeaveBridge_createSession(JNIEnv *env, jclass, jstring config_toml,
                                               jstring status_path, jboolean synthetic) {
    const std::string config = from_jstring(env, config_toml);
    const std::string path = from_jstring(env, status_path);
    char *error = nullptr;
    void *session = micweave_session_create(config.c_str(), path.c_str(),
                                            synthetic == JNI_TRUE ? 1 : 0, &error);
    if (session == nullptr && error != nullptr) {
        micweave_string_free(error);
    }
    return reinterpret_cast<jlong>(session);
}

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_lastError(JNIEnv *env, jclass, jlong handle) {
    return to_jstring(env, take(micweave_session_last_error(
                                 reinterpret_cast<void *>(handle))));
}

extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_startSession(JNIEnv *, jclass, jlong handle) {
    return micweave_session_start(reinterpret_cast<void *>(handle)) == 0 ? JNI_TRUE
                                                                        : JNI_FALSE;
}

extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_isRunning(JNIEnv *, jclass, jlong handle) {
    return micweave_session_is_running(reinterpret_cast<void *>(handle)) == 1 ? JNI_TRUE
                                                                             : JNI_FALSE;
}

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_statusJson(JNIEnv *env, jclass, jlong handle) {
    return to_jstring(env, take(micweave_session_status_json(
                                 reinterpret_cast<void *>(handle))));
}

extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_setCapture(JNIEnv *, jclass, jlong handle, jboolean enabled) {
    return micweave_session_set_capture(reinterpret_cast<void *>(handle),
                                        enabled == JNI_TRUE ? 1 : 0) == 0
               ? JNI_TRUE
               : JNI_FALSE;
}

extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_setForward(JNIEnv *env, jclass, jlong handle, jstring from,
                                            jstring to, jboolean enabled) {
    const std::string from_name = from_jstring(env, from);
    const std::string to_name = from_jstring(env, to);
    return micweave_session_set_forward(reinterpret_cast<void *>(handle), from_name.c_str(),
                                        to_name.c_str(), enabled == JNI_TRUE ? 1 : 0) == 0
               ? JNI_TRUE
               : JNI_FALSE;
}

extern "C" JNIEXPORT jboolean JNICALL
Java_dev_micweave_MicWeaveBridge_startLinkTest(JNIEnv *env, jclass, jlong handle, jstring label,
                                               jint packets, jint packets_per_sec,
                                               jint payload_bytes) {
    const std::string text = from_jstring(env, label);
    return micweave_session_start_link_test(reinterpret_cast<void *>(handle), text.c_str(),
                                            static_cast<unsigned>(packets),
                                            static_cast<unsigned>(packets_per_sec),
                                            static_cast<unsigned>(payload_bytes)) == 0
               ? JNI_TRUE
               : JNI_FALSE;
}

extern "C" JNIEXPORT void JNICALL
Java_dev_micweave_MicWeaveBridge_stopSession(JNIEnv *, jclass, jlong handle) {
    micweave_session_stop(reinterpret_cast<void *>(handle));
}

extern "C" JNIEXPORT void JNICALL
Java_dev_micweave_MicWeaveBridge_destroySession(JNIEnv *, jclass, jlong handle) {
    micweave_session_destroy(reinterpret_cast<void *>(handle));
}

extern "C" JNIEXPORT jstring JNICALL
Java_dev_micweave_MicWeaveBridge_exportDiagnostics(JNIEnv *env, jclass, jlong handle,
                                                   jstring dir) {
    const char *dir_utf = (dir == nullptr) ? nullptr : env->GetStringUTFChars(dir, nullptr);
    char *result = micweave_session_export_diagnostics(reinterpret_cast<void *>(handle), dir_utf);
    if (dir_utf != nullptr) {
        env->ReleaseStringUTFChars(dir, dir_utf);
    }
    if (result == nullptr) {
        return env->NewStringUTF("{\"ok\":false,\"kind\":\"unknown\",\"message\":\"no result\"}");
    }
    jstring out = env->NewStringUTF(result);
    micweave_string_free(result);
    return out;
}
