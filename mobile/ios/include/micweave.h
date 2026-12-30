// MicWeave C ABI 声明（iOS 壳使用）。
//
// 与 crates/micweave-ffi/src/lib.rs 导出符号一一对应。所有返回的 char * 都由
// Rust 分配，必须用 micweave_string_free 释放。
#ifndef MICWEAVE_H
#define MICWEAVE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// 不透明会话句柄。
typedef struct MicWeaveSession MicWeaveSession;

char *micweave_version(void);
void micweave_string_free(char *text);
char *micweave_platform_report_json(void);
char *micweave_devices_json(void);
int32_t micweave_config_validate(const char *config_toml, char **out_error);

MicWeaveSession *micweave_session_create(const char *config_toml,
                                         const char *status_path,
                                         int32_t synthetic,
                                         char **out_error);
int32_t micweave_session_start(MicWeaveSession *session);
char *micweave_session_last_error(MicWeaveSession *session);
int32_t micweave_session_is_running(MicWeaveSession *session);
char *micweave_session_status_json(MicWeaveSession *session);
void micweave_session_stop(MicWeaveSession *session);
void micweave_session_destroy(MicWeaveSession *session);

#ifdef __cplusplus
}
#endif

#endif  // MICWEAVE_H
