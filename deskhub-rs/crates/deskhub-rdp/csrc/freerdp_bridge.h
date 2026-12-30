#pragma once

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct DhRdpSession DhRdpSession;

/* 会话状态枚举（与 Rust RemoteSessionState 一一对应） */
#define DH_RDP_STATE_IDLE              0
#define DH_RDP_STATE_CONNECTING        1
#define DH_RDP_STATE_CONNECTED         2
#define DH_RDP_STATE_DISCONNECTING     3
#define DH_RDP_STATE_DISCONNECTED      4
#define DH_RDP_STATE_FAILED            6

typedef struct DhRdpConfig {
    const char* host;
    uint16_t port;
    const char* username;
    const char* domain;
    const char* password;
    uint32_t width;
    uint32_t height;
    uint32_t desktop_scale;
    uint32_t color_depth;
    uint32_t performance_flags;
    int32_t bitmap_persistence;
    int32_t redirect_clipboard;
    int32_t redirect_drives;
    int32_t redirect_printers;
    int32_t redirect_smartcards;
    int32_t redirect_audio;
    int32_t redirect_microphone;
    uint32_t keyboard_mode;
    int32_t console_session;
    const char* gateway_hostname;
    uint16_t gateway_port;
    const char* gateway_username;
    const char* gateway_domain;
    const char* gateway_password;
    int32_t ignore_certificate;
    uint32_t connect_timeout_ms;
} DhRdpConfig;

typedef void (*DhOnStateFn)(void* user_data, int32_t state, uint32_t disconnect_reason, const char* message);
typedef void (*DhOnResizeFn)(void* user_data, uint32_t width, uint32_t height);
typedef void (*DhOnDirtyRectFn)(
    void* user_data,
    uint32_t x,
    uint32_t y,
    uint32_t w,
    uint32_t h,
    uint32_t stride,
    const uint8_t* rgba_ptr
);
typedef void (*DhOnClipboardTextFn)(void* user_data, const char* utf8_text, size_t len);
typedef void (*DhOnClipboardDibFn)(void* user_data, const uint8_t* dib_data, size_t len);
/* 返回 1 表示用户提供凭据（允许空密码），返回 0 表示用户取消认证 */
typedef int32_t (*DhOnAuthenticateFn)(
    void* user_data,
    int32_t is_gateway,
    const char* current_user,
    const char* current_domain,
    char* out_user,
    size_t out_user_cap,
    char* out_domain,
    size_t out_domain_cap,
    char* out_password,
    size_t out_password_cap
);

typedef struct DhRdpCallbacks {
    void* user_data;
    DhOnStateFn on_state;
    DhOnResizeFn on_resize;
    DhOnDirtyRectFn on_dirty_rect;
    DhOnClipboardTextFn on_clipboard_text;
    DhOnClipboardDibFn on_clipboard_dib;
    DhOnAuthenticateFn on_authenticate;
} DhRdpCallbacks;

DhRdpSession* dh_rdp_create(const DhRdpCallbacks* callbacks);
int32_t dh_rdp_run_blocking(DhRdpSession* session, const DhRdpConfig* config);
void dh_rdp_request_disconnect(DhRdpSession* session);
void dh_rdp_destroy(DhRdpSession* session);

int32_t dh_rdp_send_mouse(DhRdpSession* session, uint16_t flags, uint16_t x, uint16_t y);
int32_t dh_rdp_send_key(DhRdpSession* session, uint16_t flags, uint16_t scancode);
int32_t dh_rdp_send_unicode(DhRdpSession* session, uint16_t flags, uint16_t codepoint);
int32_t dh_rdp_set_clipboard_text(DhRdpSession* session, const char* utf8_text, size_t len);
int32_t dh_rdp_set_clipboard_dib(DhRdpSession* session, const uint8_t* dib_data, size_t len);
int32_t dh_rdp_sync_local_clipboard(DhRdpSession* session);
int32_t dh_rdp_request_resize(
    DhRdpSession* session,
    uint32_t width,
    uint32_t height,
    uint32_t desktop_scale,
    uint32_t device_scale
);
int32_t dh_rdp_capture_full_rgba(
    DhRdpSession* session,
    uint8_t** out_buf,
    uint32_t* out_w,
    uint32_t* out_h
);
void dh_rdp_free_buffer(uint8_t* buf);

#ifdef __cplusplus
}
#endif
