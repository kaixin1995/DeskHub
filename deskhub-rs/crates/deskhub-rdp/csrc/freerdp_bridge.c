#include "freerdp_bridge.h"
#ifdef _WIN32
#include "win_cliprdr.h"
#endif

#include <stdlib.h>
#include <string.h>
#include <stdio.h>

#include <winpr/winsock.h>
#include <winpr/synch.h>
#include <winpr/crt.h>
#include <winpr/string.h>
#include <freerdp/freerdp.h>
#include <freerdp/addin.h>
#include <freerdp/client.h>
#include <freerdp/gdi/gdi.h>
#include <freerdp/client/channels.h>
#include <freerdp/client/cliprdr.h>
#include <freerdp/client/disp.h>
#include <freerdp/client/rdpgfx.h>
#include <freerdp/gdi/gfx.h>
#include <freerdp/channels/channels.h>
#include <freerdp/channels/cliprdr.h>
#include <freerdp/event.h>
#include <freerdp/input.h>
#include <freerdp/settings.h>

static INIT_ONCE g_dh_freerdp_init_once = INIT_ONCE_STATIC_INIT;

static BOOL dh_try_set_openssl_modules_from_module(HMODULE mod) {
    char mod_path[MAX_PATH * 2];
    DWORD n = GetModuleFileNameA(mod, mod_path, (DWORD)sizeof(mod_path));
    if (n == 0 || n >= sizeof(mod_path)) return FALSE;
    char* slash = strrchr(mod_path, '\\');
    if (!slash) slash = strrchr(mod_path, '/');
    if (!slash) return FALSE;
    *slash = '\0';

    char probe[MAX_PATH * 2 + 32];
    snprintf(probe, sizeof(probe), "%s\\legacy.dll", mod_path);
    if (GetFileAttributesA(probe) != INVALID_FILE_ATTRIBUTES) {
        SetEnvironmentVariableA("OPENSSL_MODULES", mod_path);
        _putenv_s("OPENSSL_MODULES", mod_path);
        return TRUE;
    }
    snprintf(probe, sizeof(probe), "%s\\ossl-modules\\legacy.dll", mod_path);
    if (GetFileAttributesA(probe) != INVALID_FILE_ATTRIBUTES) {
        char ossl_dir[MAX_PATH * 2 + 16];
        snprintf(ossl_dir, sizeof(ossl_dir), "%s\\ossl-modules", mod_path);
        SetEnvironmentVariableA("OPENSSL_MODULES", ossl_dir);
        _putenv_s("OPENSSL_MODULES", ossl_dir);
        return TRUE;
    }
    return FALSE;
}

static void dh_ensure_openssl_legacy_provider_path(void) {
    char existing[MAX_PATH];
    if (GetEnvironmentVariableA("OPENSSL_MODULES", existing, (DWORD)sizeof(existing)) > 0) {
        return;
    }
    if (dh_try_set_openssl_modules_from_module(NULL)) return;
    HMODULE h_crypto = GetModuleHandleA("libcrypto-3-x64.dll");
    if (h_crypto && dh_try_set_openssl_modules_from_module(h_crypto)) return;
    HMODULE h_freerdp = GetModuleHandleA("freerdp3.dll");
    if (h_freerdp) {
        (void)dh_try_set_openssl_modules_from_module(h_freerdp);
    }
}

static BOOL CALLBACK dh_freerdp_global_init_cb(PINIT_ONCE init_once, PVOID param, PVOID* ctx) {
    (void)init_once;
    (void)param;
    (void)ctx;
    /* 必须在首次 OpenSSL/WinPR 初始化前配置 OPENSSL_MODULES 指向 legacy.dll 所在目录，
     * 否则 OpenSSL 3 无法加载 MD4/RC4，导致 Windows NLA/NTLM 认证与 RDP 加密全面失败。 */
    dh_ensure_openssl_legacy_provider_path();
    WSADATA wsa;
    memset(&wsa, 0, sizeof(wsa));
    (void)WSAStartup(MAKEWORD(2, 2), &wsa);
    /* 必须注册静态通道插件提供器，否则 vcpkg 静态编译进 freerdp-client3.dll 的
     * drdynvc / rdpgfx / disp / cliprdr / rdpsnd / rdpdr 无法加载，导致
     * freerdp_connect 在 PreConnect/LoadChannels 阶段直接报 PRE_CONNECT_FAILED。 */
    freerdp_register_addin_provider(freerdp_channels_load_static_addin_entry, 0);
    return TRUE;
}

static void dh_freerdp_ensure_global_init(void) {
    InitOnceExecuteOnce(&g_dh_freerdp_init_once, dh_freerdp_global_init_cb, NULL, NULL);
}

typedef struct DhRdpContext {
    rdpClientContext common;
    DhRdpSession* owner;
    DispClientContext* disp;
    CliprdrClientContext* cliprdr;
#ifdef _WIN32
    DhWinCliprdr* win_clip;
#endif
} DhRdpContext;

struct DhRdpSession {
    DhRdpCallbacks cb;
    freerdp* instance;
    /* 分离无嵌套叶锁，彻底消除外部 FFI 调用与 FreeRDP 回调之间的 AB-BA 死锁：
     * - state_lock : 仅保护 instance / closing / active_calls（绝不持锁调用 FreeRDP）
     * - input_lock : 仅串行化外部键鼠/Unicode 发送（FreeRDP 回调永不获取）
     * - cmd_lock   : 仅保护待在 FreeRDP 事件循环线程执行的 resize 请求队列
     * - clip_lock  : 仅保护本地剪贴板 UTF-16 缓冲与远端格式状态
     * - gdi_lock   : 仅保护 gdi_resize / gdi_free / capture_full_rgba 帧缓冲访问 */
    CRITICAL_SECTION state_lock;
    CRITICAL_SECTION input_lock;
    CRITICAL_SECTION cmd_lock;
    CRITICAL_SECTION clip_lock;
    CRITICAL_SECTION gdi_lock;
    HANDLE cmd_event;
    HANDLE drain_event;
    BOOL closing;
    int32_t active_calls;
    volatile LONG stop_requested;
    volatile LONG connected;
    volatile LONG auth_cancelled;
    BOOL explicit_empty_pass;
    BOOL used_explicit_empty_pass;
    BOOL pending_resize;
    uint32_t pending_resize_w;
    uint32_t pending_resize_h;
    uint32_t pending_resize_desktop_scale;
    uint32_t pending_resize_device_scale;
    BOOL pending_clip_announce;
    uint32_t local_clip_kind; /* 0=none, 1=CF_UNICODETEXT, 2=CF_DIB, 3=native_announce */
    char* local_clip_utf8;
    size_t local_clip_utf8_len;
    uint8_t* local_clip_utf16;
    uint32_t local_clip_utf16_len;
    uint8_t* local_clip_dib;
    uint32_t local_clip_dib_len;
    uint32_t pending_clip_format;
};

static uint32_t dh_quantize_device_scale(uint32_t scale) {
    /* [MS-RDPEDISP] 2.2.2.2.1 仅允许 100 / 140 / 180 离散值 */
    if (scale >= 160) return 180;
    if (scale >= 120) return 140;
    return 100;
}

static freerdp* dh_try_enter_instance(DhRdpSession* session, BOOL require_connected) {
    if (!session) return NULL;
    freerdp* inst = NULL;
    EnterCriticalSection(&session->state_lock);
    if (!session->closing && session->instance && session->instance->context) {
        if (!require_connected || InterlockedCompareExchange(&session->connected, 0, 0)) {
            session->active_calls++;
            inst = session->instance;
        }
    }
    LeaveCriticalSection(&session->state_lock);
    return inst;
}

static void dh_leave_instance(DhRdpSession* session) {
    if (!session) return;
    BOOL wake = FALSE;
    EnterCriticalSection(&session->state_lock);
    if (session->active_calls > 0) {
        session->active_calls--;
    }
    if (session->closing && session->active_calls == 0) {
        wake = TRUE;
    }
    LeaveCriticalSection(&session->state_lock);
    if (wake && session->drain_event) {
        SetEvent(session->drain_event);
    }
}

/* 在 FreeRDP 事件循环线程安全执行待处理的 DISP resize 与 CLIPRDR 广播（同线程拥有 dh->disp / dh->cliprdr，零跨线程 UAF、零死锁） */
static void dh_process_pending_commands(DhRdpSession* session, freerdp* instance) {
    if (!session || !instance || !instance->context) return;
    DhRdpContext* dh = (DhRdpContext*)instance->context;

    if (dh->disp && dh->disp->SendMonitorLayout) {
        BOOL do_resize = FALSE;
        uint32_t rw = 0, rh = 0, rdesk = 100, rdev = 100;
        EnterCriticalSection(&session->cmd_lock);
        if (session->pending_resize) {
            do_resize = TRUE;
            rw = session->pending_resize_w;
            rh = session->pending_resize_h;
            rdesk = session->pending_resize_desktop_scale;
            rdev = session->pending_resize_device_scale;
            session->pending_resize = FALSE;
        }
        LeaveCriticalSection(&session->cmd_lock);

        if (do_resize) {
            DISPLAY_CONTROL_MONITOR_LAYOUT layout;
            memset(&layout, 0, sizeof(layout));
            layout.Flags = DISPLAY_CONTROL_MONITOR_PRIMARY;
            layout.Left = 0;
            layout.Top = 0;
            layout.Width = rw;
            layout.Height = rh;
            layout.Orientation = ORIENTATION_LANDSCAPE;
            layout.DesktopScaleFactor = rdesk;
            layout.DeviceScaleFactor = rdev;
            (void)dh->disp->SendMonitorLayout(dh->disp, 1, &layout);
        }
    }

#ifdef _WIN32
    if (dh->win_clip) {
        BOOL do_clip = FALSE;
        uint32_t kind = 0;
        char* utf8_copy = NULL;
        size_t utf8_len = 0;
        uint8_t* dib_copy = NULL;
        uint32_t dib_len = 0;

        EnterCriticalSection(&session->clip_lock);
        if (session->pending_clip_announce) {
            do_clip = TRUE;
            kind = session->local_clip_kind;
            session->pending_clip_announce = FALSE;
            if (kind == 1 && session->local_clip_utf8 && session->local_clip_utf8_len > 0) {
                utf8_len = session->local_clip_utf8_len;
                utf8_copy = (char*)malloc(utf8_len + 1);
                if (utf8_copy) {
                    memcpy(utf8_copy, session->local_clip_utf8, utf8_len);
                    utf8_copy[utf8_len] = '\0';
                }
            } else if (kind == 2 && session->local_clip_dib && session->local_clip_dib_len > 0) {
                dib_len = session->local_clip_dib_len;
                dib_copy = (uint8_t*)malloc(dib_len);
                if (dib_copy) {
                    memcpy(dib_copy, session->local_clip_dib, dib_len);
                }
            }
        }
        LeaveCriticalSection(&session->clip_lock);

        if (do_clip) {
            if (kind == 1 && utf8_copy) {
                (void)dh_winclip_push_text(dh->win_clip, utf8_copy, utf8_len);
            } else if (kind == 2 && dib_copy) {
                (void)dh_winclip_push_dib(dh->win_clip, dib_copy, dib_len);
            } else if (kind == 3) {
                dh_winclip_announce_local(dh->win_clip);
            }
        }
        free(utf8_copy);
        free(dib_copy);
    }
#else
    if (dh->cliprdr && dh->cliprdr->ClientFormatList) {
        BOOL do_clip = FALSE;
        uint32_t kind = 0;
        EnterCriticalSection(&session->clip_lock);
        if (session->pending_clip_announce) {
            do_clip = TRUE;
            kind = session->local_clip_kind;
            session->pending_clip_announce = FALSE;
        }
        LeaveCriticalSection(&session->clip_lock);

        if (do_clip && (kind == 1 || kind == 2)) {
            CLIPRDR_FORMAT fmt;
            memset(&fmt, 0, sizeof(fmt));
            fmt.formatId = (kind == 2) ? CF_DIB : CF_UNICODETEXT;
            CLIPRDR_FORMAT_LIST list;
            memset(&list, 0, sizeof(list));
            list.common.msgType = CB_FORMAT_LIST;
            list.numFormats = 1;
            list.formats = &fmt;
            (void)dh->cliprdr->ClientFormatList(dh->cliprdr, &list);
        }
    }
#endif
}

/* ============================================================================
 * CLIPRDR 双向文本剪贴板通道
 * ============================================================================ */

#ifndef _WIN32
static UINT dh_clip_send_capabilities(CliprdrClientContext* cliprdr) {
    CLIPRDR_CAPABILITIES caps;
    CLIPRDR_GENERAL_CAPABILITY_SET general;
    memset(&caps, 0, sizeof(caps));
    memset(&general, 0, sizeof(general));
    general.capabilitySetType = CB_CAPSTYPE_GENERAL;
    general.capabilitySetLength = CB_CAPSTYPE_GENERAL_LEN;
    general.version = CB_CAPS_VERSION_2;
    general.generalFlags = CB_USE_LONG_FORMAT_NAMES;
    caps.cCapabilitiesSets = 1;
    caps.capabilitySets = (CLIPRDR_CAPABILITY_SET*)&general;
    return cliprdr->ClientCapabilities ? cliprdr->ClientCapabilities(cliprdr, &caps) : CHANNEL_RC_OK;
}

static UINT dh_clip_monitor_ready(CliprdrClientContext* cliprdr, const CLIPRDR_MONITOR_READY* ready) {
    (void)ready;
    if (!cliprdr) return CHANNEL_RC_OK;
    dh_clip_send_capabilities(cliprdr);
    CLIPRDR_FORMAT_LIST list;
    memset(&list, 0, sizeof(list));
    list.common.msgType = CB_FORMAT_LIST;
    if (cliprdr->ClientFormatList) {
        return cliprdr->ClientFormatList(cliprdr, &list);
    }
    return CHANNEL_RC_OK;
}

static UINT dh_clip_server_capabilities(CliprdrClientContext* cliprdr, const CLIPRDR_CAPABILITIES* caps) {
    (void)cliprdr;
    (void)caps;
    return CHANNEL_RC_OK;
}

static UINT dh_clip_server_format_list(CliprdrClientContext* cliprdr, const CLIPRDR_FORMAT_LIST* list) {
    if (!cliprdr || !list) return CHANNEL_RC_OK;
    DhRdpSession* session = (DhRdpSession*)cliprdr->custom;

    CLIPRDR_FORMAT_LIST_RESPONSE resp;
    memset(&resp, 0, sizeof(resp));
    resp.common.msgType = CB_FORMAT_LIST_RESPONSE;
    resp.common.msgFlags = CB_RESPONSE_OK;
    if (cliprdr->ClientFormatListResponse) {
        cliprdr->ClientFormatListResponse(cliprdr, &resp);
    }

    uint32_t chosen = 0;
    uint32_t dib_candidate = 0;
    for (uint32_t i = 0; i < list->numFormats; ++i) {
        uint32_t fid = list->formats[i].formatId;
        if (fid == CF_UNICODETEXT) {
            chosen = CF_UNICODETEXT;
            break;
        }
        if (fid == CF_TEXT && chosen == 0) {
            chosen = CF_TEXT;
        }
        if (fid == CF_DIB) {
            dib_candidate = CF_DIB;
        } else if (fid == CF_DIBV5 && dib_candidate == 0) {
            dib_candidate = CF_DIBV5;
        }
    }
    if (chosen == 0 && dib_candidate != 0) {
        chosen = dib_candidate;
    }

    if (chosen != 0 && cliprdr->ClientFormatDataRequest) {
        if (session) {
            EnterCriticalSection(&session->clip_lock);
            session->pending_clip_format = chosen;
            LeaveCriticalSection(&session->clip_lock);
        }
        CLIPRDR_FORMAT_DATA_REQUEST req;
        memset(&req, 0, sizeof(req));
        req.common.msgType = CB_FORMAT_DATA_REQUEST;
        req.requestedFormatId = chosen;
        return cliprdr->ClientFormatDataRequest(cliprdr, &req);
    }
    return CHANNEL_RC_OK;
}

static UINT dh_clip_server_format_list_response(CliprdrClientContext* cliprdr, const CLIPRDR_FORMAT_LIST_RESPONSE* resp) {
    (void)cliprdr;
    (void)resp;
    return CHANNEL_RC_OK;
}

static UINT dh_clip_server_format_data_request(CliprdrClientContext* cliprdr, const CLIPRDR_FORMAT_DATA_REQUEST* req) {
    if (!cliprdr || !req) return CHANNEL_RC_OK;
    DhRdpSession* session = (DhRdpSession*)cliprdr->custom;
    CLIPRDR_FORMAT_DATA_RESPONSE resp;
    memset(&resp, 0, sizeof(resp));
    resp.common.msgType = CB_FORMAT_DATA_RESPONSE;

    uint8_t* copy = NULL;
    uint32_t len = 0;
    if (session && req->requestedFormatId == CF_UNICODETEXT) {
        EnterCriticalSection(&session->clip_lock);
        if (session->local_clip_kind == 1 && session->local_clip_utf16 && session->local_clip_utf16_len > 0) {
            copy = (uint8_t*)malloc(session->local_clip_utf16_len);
            if (copy) {
                memcpy(copy, session->local_clip_utf16, session->local_clip_utf16_len);
                len = session->local_clip_utf16_len;
            }
        }
        LeaveCriticalSection(&session->clip_lock);
    } else if (session && (req->requestedFormatId == CF_DIB || req->requestedFormatId == CF_DIBV5)) {
        EnterCriticalSection(&session->clip_lock);
        if (session->local_clip_kind == 2 && session->local_clip_dib && session->local_clip_dib_len > 0) {
            copy = (uint8_t*)malloc(session->local_clip_dib_len);
            if (copy) {
                memcpy(copy, session->local_clip_dib, session->local_clip_dib_len);
                len = session->local_clip_dib_len;
            }
        }
        LeaveCriticalSection(&session->clip_lock);
    }

    if (copy && len > 0) {
        resp.common.msgFlags = CB_RESPONSE_OK;
        resp.common.dataLen = len;
        resp.requestedFormatData = copy;
    } else {
        resp.common.msgFlags = CB_RESPONSE_FAIL;
    }
    UINT rc = cliprdr->ClientFormatDataResponse ? cliprdr->ClientFormatDataResponse(cliprdr, &resp) : CHANNEL_RC_OK;
    if (copy) free(copy);
    return rc;
}

static UINT dh_clip_server_format_data_response(CliprdrClientContext* cliprdr, const CLIPRDR_FORMAT_DATA_RESPONSE* resp) {
    if (!cliprdr || !resp || !resp->requestedFormatData || resp->common.dataLen == 0) return CHANNEL_RC_OK;
    if ((resp->common.msgFlags & CB_RESPONSE_OK) == 0) return CHANNEL_RC_OK;

    DhRdpSession* session = (DhRdpSession*)cliprdr->custom;
    if (!session) return CHANNEL_RC_OK;

    uint32_t fmt = CF_UNICODETEXT;
    EnterCriticalSection(&session->clip_lock);
    fmt = session->pending_clip_format ? session->pending_clip_format : CF_UNICODETEXT;
    LeaveCriticalSection(&session->clip_lock);

    if (fmt == CF_DIB || fmt == CF_DIBV5) {
        if (session->cb.on_clipboard_dib && resp->common.dataLen >= 40) {
            session->cb.on_clipboard_dib(
                session->cb.user_data,
                resp->requestedFormatData,
                (size_t)resp->common.dataLen
            );
        }
        return CHANNEL_RC_OK;
    }

    if (!session->cb.on_clipboard_text) return CHANNEL_RC_OK;

    if (fmt == CF_UNICODETEXT) {
        int wchar_len = (int)(resp->common.dataLen / 2);
        const WCHAR* wptr = (const WCHAR*)resp->requestedFormatData;
        while (wchar_len > 0 && wptr[wchar_len - 1] == 0) {
            wchar_len--;
        }
        if (wchar_len <= 0) return CHANNEL_RC_OK;
        int utf8_len = WideCharToMultiByte(CP_UTF8, 0, wptr, wchar_len, NULL, 0, NULL, NULL);
        if (utf8_len > 0) {
            char* utf8 = (char*)malloc((size_t)utf8_len + 1);
            if (utf8) {
                WideCharToMultiByte(CP_UTF8, 0, wptr, wchar_len, utf8, utf8_len, NULL, NULL);
                utf8[utf8_len] = '\0';
                session->cb.on_clipboard_text(session->cb.user_data, utf8, (size_t)utf8_len);
                free(utf8);
            }
        }
    } else if (fmt == CF_TEXT) {
        size_t len = resp->common.dataLen;
        const char* ptr = (const char*)resp->requestedFormatData;
        while (len > 0 && ptr[len - 1] == '\0') {
            len--;
        }
        if (len > 0) {
            /* 将 Windows ANSI（如 GBK）先转 UTF-16 再转 UTF-8，确保非 ASCII 中文文本不丢弃 */
            int wlen = MultiByteToWideChar(CP_ACP, 0, ptr, (int)len, NULL, 0);
            if (wlen > 0) {
                WCHAR* wtmp = (WCHAR*)malloc((size_t)wlen * sizeof(WCHAR));
                if (wtmp) {
                    MultiByteToWideChar(CP_ACP, 0, ptr, (int)len, wtmp, wlen);
                    int utf8_len = WideCharToMultiByte(CP_UTF8, 0, wtmp, wlen, NULL, 0, NULL, NULL);
                    if (utf8_len > 0) {
                        char* utf8 = (char*)malloc((size_t)utf8_len + 1);
                        if (utf8) {
                            WideCharToMultiByte(CP_UTF8, 0, wtmp, wlen, utf8, utf8_len, NULL, NULL);
                            utf8[utf8_len] = '\0';
                            session->cb.on_clipboard_text(session->cb.user_data, utf8, (size_t)utf8_len);
                            free(utf8);
                        }
                    }
                    free(wtmp);
                }
            }
        }
    }
    return CHANNEL_RC_OK;
}

static void dh_clip_attach(DhRdpContext* dh, CliprdrClientContext* cliprdr) {
    if (!dh || !cliprdr) return;
    dh->cliprdr = cliprdr;
    cliprdr->custom = dh->owner;
    cliprdr->MonitorReady = dh_clip_monitor_ready;
    cliprdr->ServerCapabilities = dh_clip_server_capabilities;
    cliprdr->ServerFormatList = dh_clip_server_format_list;
    cliprdr->ServerFormatListResponse = dh_clip_server_format_list_response;
    cliprdr->ServerFormatDataRequest = dh_clip_server_format_data_request;
    cliprdr->ServerFormatDataResponse = dh_clip_server_format_data_response;
}
#endif /* !_WIN32 */

/* ============================================================================
 * GDI 脏矩形回调与通道订阅
 * ============================================================================ */

static BOOL dh_begin_paint(rdpContext* context) {
    if (!context || !context->gdi || !context->gdi->primary || !context->gdi->primary->hdc) return FALSE;
    HGDI_WND hwnd = context->gdi->primary->hdc->hwnd;
    if (hwnd && hwnd->invalid) {
        hwnd->invalid->null = TRUE;
        hwnd->ninvalid = 0;
    }
    return TRUE;
}

static void dh_emit_clamped_dirty_rect(
    DhRdpSession* session,
    rdpGdi* gdi,
    int32_t x,
    int32_t y,
    int32_t w,
    int32_t h
) {
    if (x < 0) { w += x; x = 0; }
    if (y < 0) { h += y; y = 0; }
    if (x >= gdi->width || y >= gdi->height) return;
    if (x + w > gdi->width) w = gdi->width - x;
    if (y + h > gdi->height) h = gdi->height - y;
    if (w <= 0 || h <= 0) return;

    uint32_t stride = (uint32_t)gdi->stride;
    const uint8_t* origin = gdi->primary_buffer + ((size_t)y * stride) + ((size_t)x * 4);
    session->cb.on_dirty_rect(
        session->cb.user_data,
        (uint32_t)x,
        (uint32_t)y,
        (uint32_t)w,
        (uint32_t)h,
        stride,
        origin
    );
}

static BOOL dh_end_paint(rdpContext* context) {
    if (!context || !context->gdi || !context->gdi->primary || !context->gdi->primary->hdc) return FALSE;
    DhRdpContext* dh = (DhRdpContext*)context;
    DhRdpSession* session = dh->owner;
    rdpGdi* gdi = context->gdi;
    HGDI_WND hwnd = gdi->primary->hdc->hwnd;
    if (!hwnd || !hwnd->invalid) return TRUE;

    if (hwnd->invalid->null ||
        !session || !session->cb.on_dirty_rect ||
        InterlockedCompareExchange(&session->stop_requested, 0, 0) ||
        !gdi->primary_buffer) {
        hwnd->invalid->null = TRUE;
        hwnd->ninvalid = 0;
        return TRUE;
    }

    BOOL use_subrects = FALSE;
    if (hwnd->ninvalid > 1 && hwnd->cinvalid != NULL) {
        uint64_t union_area = (uint64_t)(hwnd->invalid->w > 0 ? hwnd->invalid->w : 0) *
                              (uint64_t)(hwnd->invalid->h > 0 ? hwnd->invalid->h : 0);
        uint64_t sum_area = 0;
        for (int32_t i = 0; i < hwnd->ninvalid; ++i) {
            if (!hwnd->cinvalid[i].null && hwnd->cinvalid[i].w > 0 && hwnd->cinvalid[i].h > 0) {
                sum_area += (uint64_t)hwnd->cinvalid[i].w * (uint64_t)hwnd->cinvalid[i].h;
            }
        }
        /* 当离散子矩形总面积小于外接包围盒 60%（如闪烁光标 + 任务栏时钟）时逐子块发送，显著节省带宽 */
        if (sum_area > 0 && union_area > 0 && (sum_area * 100ULL) < (union_area * 60ULL)) {
            use_subrects = TRUE;
        }
    }

    if (use_subrects) {
        for (int32_t i = 0; i < hwnd->ninvalid; ++i) {
            if (!hwnd->cinvalid[i].null && hwnd->cinvalid[i].w > 0 && hwnd->cinvalid[i].h > 0) {
                dh_emit_clamped_dirty_rect(
                    session, gdi,
                    hwnd->cinvalid[i].x, hwnd->cinvalid[i].y,
                    hwnd->cinvalid[i].w, hwnd->cinvalid[i].h
                );
            }
        }
    } else {
        dh_emit_clamped_dirty_rect(
            session, gdi,
            hwnd->invalid->x, hwnd->invalid->y,
            hwnd->invalid->w, hwnd->invalid->h
        );
    }

    hwnd->invalid->null = TRUE;
    hwnd->ninvalid = 0;
    return TRUE;
}

static BOOL dh_desktop_resize(rdpContext* context) {
    if (!context || !context->gdi || !context->settings) return FALSE;
    uint32_t w = freerdp_settings_get_uint32(context->settings, FreeRDP_DesktopWidth);
    uint32_t h = freerdp_settings_get_uint32(context->settings, FreeRDP_DesktopHeight);
    DhRdpContext* dh = (DhRdpContext*)context;
    BOOL resized = FALSE;
    if (dh->owner) {
        EnterCriticalSection(&dh->owner->gdi_lock);
        resized = gdi_resize(context->gdi, w, h);
        LeaveCriticalSection(&dh->owner->gdi_lock);
    } else {
        resized = gdi_resize(context->gdi, w, h);
    }
    if (!resized) return FALSE;

    if (dh->owner && dh->owner->cb.on_resize) {
        dh->owner->cb.on_resize(dh->owner->cb.user_data, w, h);
    }
    return TRUE;
}

static void dh_on_channel_connected(void* context, const ChannelConnectedEventArgs* e) {
    DhRdpContext* dh = (DhRdpContext*)context;
    if (!dh || !e || !e->name) return;

    if (strcmp(e->name, RDPGFX_DVC_CHANNEL_NAME) == 0) {
        if (dh->common.context.gdi) {
            gdi_graphics_pipeline_init(dh->common.context.gdi, (RdpgfxClientContext*)e->pInterface);
        }
    } else if (strcmp(e->name, DISP_DVC_CHANNEL_NAME) == 0) {
        dh->disp = (DispClientContext*)e->pInterface;
        if (dh->owner && dh->owner->cmd_event) {
            SetEvent(dh->owner->cmd_event);
        }
    } else if (strcmp(e->name, CLIPRDR_SVC_CHANNEL_NAME) == 0) {
#ifdef _WIN32
        if (dh->win_clip) {
            dh_winclip_destroy(dh->win_clip);
            dh->win_clip = NULL;
        }
        dh->cliprdr = (CliprdrClientContext*)e->pInterface;
        dh->win_clip = dh_winclip_create(dh->cliprdr);
#else
        dh_clip_attach(dh, (CliprdrClientContext*)e->pInterface);
#endif
        if (dh->owner && dh->owner->cmd_event) {
            SetEvent(dh->owner->cmd_event);
        }
    }
}

static void dh_on_channel_disconnected(void* context, const ChannelDisconnectedEventArgs* e) {
    DhRdpContext* dh = (DhRdpContext*)context;
    if (!dh || !e || !e->name) return;

    if (strcmp(e->name, RDPGFX_DVC_CHANNEL_NAME) == 0) {
        if (dh->common.context.gdi) {
            gdi_graphics_pipeline_uninit(dh->common.context.gdi, (RdpgfxClientContext*)e->pInterface);
        }
    } else if (strcmp(e->name, DISP_DVC_CHANNEL_NAME) == 0) {
        dh->disp = NULL;
    } else if (strcmp(e->name, CLIPRDR_SVC_CHANNEL_NAME) == 0) {
#ifdef _WIN32
        if (dh->win_clip) {
            dh_winclip_destroy(dh->win_clip);
            dh->win_clip = NULL;
        }
#endif
        dh->cliprdr = NULL;
    }
}

static BOOL dh_pre_connect(freerdp* instance) {
    if (!instance || !instance->context || !instance->context->settings) return FALSE;
    rdpContext* ctx = instance->context;
    rdpSettings* s = ctx->settings;

    if (!freerdp_settings_set_uint32(s, FreeRDP_OsMajorType, OSMAJORTYPE_WINDOWS)) return FALSE;
    if (!freerdp_settings_set_uint32(s, FreeRDP_OsMinorType, OSMINORTYPE_WINDOWS_NT)) return FALSE;
    if (!freerdp_settings_set_bool(s, FreeRDP_SupportGraphicsPipeline, TRUE)) return FALSE;
    if (!freerdp_settings_set_bool(s, FreeRDP_SupportDynamicChannels, TRUE)) return FALSE;
    if (!freerdp_settings_set_bool(s, FreeRDP_SupportDisplayControl, TRUE)) return FALSE;

    /* 高性能图形管线加速：启用 RDPGFX Progressive / Planar / RemoteFX / NSCodec / FastPath / FrameMarker，
     * 显著降低画面更新延迟与网络带宽，媲美系统原生 mstsc 流畅度（显式关闭未编译的 H264 防止黑屏）。 */
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxThinClient, FALSE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxSmallCache, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxProgressive, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxProgressiveV2, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxPlanar, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxH264, FALSE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxAVC444, FALSE);
    (void)freerdp_settings_set_bool(s, FreeRDP_GfxAVC444v2, FALSE);
    (void)freerdp_settings_set_bool(s, FreeRDP_RemoteFxCodec, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_NSCodec, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_FastPathOutput, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_FastPathInput, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_FrameMarkerCommandEnabled, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_SurfaceFrameMarkerEnabled, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_NetworkAutoDetect, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_CompressionEnabled, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_SupportHeartbeatPdu, TRUE);
    (void)freerdp_settings_set_bool(s, FreeRDP_AllowFontSmoothing, TRUE);
    (void)freerdp_settings_set_uint32(s, FreeRDP_ConnectionType, CONNECTION_TYPE_LAN);
    (void)freerdp_settings_set_uint32(s, FreeRDP_LargePointerFlag, LARGE_POINTER_FLAG_96x96);

    /* 幂等订阅通道事件（避免服务器重定向二次 PreConnect 时重复注册）；
     * 通道加载统一交由 instance->LoadChannels = freerdp_client_load_channels，
     * 供 FreeRDP 3 的 utils_reload_channels 在 PreConnect 后统一重建并加载静态/动态通道。 */
    PubSub_UnsubscribeChannelConnected(ctx->pubSub, dh_on_channel_connected);
    PubSub_UnsubscribeChannelDisconnected(ctx->pubSub, dh_on_channel_disconnected);
    PubSub_SubscribeChannelConnected(ctx->pubSub, dh_on_channel_connected);
    PubSub_SubscribeChannelDisconnected(ctx->pubSub, dh_on_channel_disconnected);

    return TRUE;
}

static BOOL dh_post_connect(freerdp* instance) {
    if (!instance || !instance->context) return FALSE;
    rdpContext* ctx = instance->context;
    DhRdpContext* dh = (DhRdpContext*)ctx;

    if (!gdi_init(instance, PIXEL_FORMAT_RGBA32)) {
        return FALSE;
    }

    ctx->update->BeginPaint = dh_begin_paint;
    ctx->update->EndPaint = dh_end_paint;
    ctx->update->DesktopResize = dh_desktop_resize;

    if (dh->owner) {
        InterlockedExchange(&dh->owner->connected, 1);
        uint32_t w = freerdp_settings_get_uint32(ctx->settings, FreeRDP_DesktopWidth);
        uint32_t h = freerdp_settings_get_uint32(ctx->settings, FreeRDP_DesktopHeight);
        if (dh->owner->cb.on_resize) {
            dh->owner->cb.on_resize(dh->owner->cb.user_data, w, h);
        }
        if (dh->owner->cb.on_state) {
            dh->owner->cb.on_state(dh->owner->cb.user_data, DH_RDP_STATE_CONNECTED, 0, NULL);
        }
    }
    return TRUE;
}

static void dh_post_disconnect(freerdp* instance) {
    if (!instance || !instance->context) return;
    rdpContext* ctx = instance->context;
    DhRdpContext* dh = (DhRdpContext*)ctx;

    PubSub_UnsubscribeChannelConnected(ctx->pubSub, dh_on_channel_connected);
    PubSub_UnsubscribeChannelDisconnected(ctx->pubSub, dh_on_channel_disconnected);

#ifdef _WIN32
    if (dh->win_clip) {
        dh_winclip_destroy(dh->win_clip);
        dh->win_clip = NULL;
    }
#endif
    dh->disp = NULL;
    dh->cliprdr = NULL;
    if (dh->owner) {
        InterlockedExchange(&dh->owner->connected, 0);
        EnterCriticalSection(&dh->owner->gdi_lock);
        gdi_free(instance);
        LeaveCriticalSection(&dh->owner->gdi_lock);
    } else {
        gdi_free(instance);
    }
}

static void dh_detach_and_drain_instance(DhRdpSession* session, freerdp* instance) {
    if (!session) return;
    BOOL need_wait = FALSE;
    EnterCriticalSection(&session->state_lock);
    session->closing = TRUE;
    InterlockedExchange(&session->connected, 0);
    session->instance = NULL;
    if (session->active_calls > 0) {
        need_wait = TRUE;
        if (session->drain_event) {
            ResetEvent(session->drain_event);
        }
    }
    LeaveCriticalSection(&session->state_lock);

    if (need_wait) {
        if (instance && instance->context) {
            freerdp_abort_connect_context(instance->context);
        }
        if (session->drain_event) {
            WaitForSingleObject(session->drain_event, 5000);
        }
    }
}

static BOOL dh_authenticate_ex(
    freerdp* instance,
    char** username,
    char** password,
    char** domain,
    rdp_auth_reason reason
) {
    if (!instance || !instance->context || !username || !password || !domain) return FALSE;
    DhRdpContext* dh = (DhRdpContext*)instance->context;
    DhRdpSession* session = dh->owner;
    if (!session || InterlockedCompareExchange(&session->stop_requested, 0, 0)) {
        return FALSE;
    }

    /* 非 NLA 协议（纯 TLS / 传统 RDP）允许直接进入远端系统图形登录界面，不额外弹窗打断 */
    if (reason == AUTH_TLS || reason == AUTH_RDP) {
        return TRUE;
    }

    int32_t is_gateway = (reason == GW_AUTH_HTTP || reason == GW_AUTH_RDG || reason == GW_AUTH_RPC) ? 1 : 0;
    const char* cur_user = (*username) ? *username : "";
    const char* cur_domain = (*domain) ? *domain : "";

    /* 若调用方显式传入空密码（例如用户在凭据弹窗中刻意提交了无密码账户），首次 NLA 回调直接放行空密码，
     * 避免 FreeRDP 因 settings 中密码为空串而再次弹出第二次凭据窗口。 */
    if (!is_gateway &&
        session->explicit_empty_pass &&
        !session->used_explicit_empty_pass &&
        cur_user[0] != '\0') {
        session->used_explicit_empty_pass = TRUE;
        free(*password);
        *password = _strdup("");
        return (*password != NULL) ? TRUE : FALSE;
    }

    if (!session->cb.on_authenticate) {
        return FALSE;
    }

    char out_user[256];
    char out_domain[256];
    char out_pass[512];
    memset(out_user, 0, sizeof(out_user));
    memset(out_domain, 0, sizeof(out_domain));
    memset(out_pass, 0, sizeof(out_pass));

    int32_t accepted = session->cb.on_authenticate(
        session->cb.user_data,
        is_gateway,
        cur_user,
        cur_domain,
        out_user,
        sizeof(out_user),
        out_domain,
        sizeof(out_domain),
        out_pass,
        sizeof(out_pass)
    );

    if (accepted <= 0 || InterlockedCompareExchange(&session->stop_requested, 0, 0)) {
        SecureZeroMemory(out_pass, sizeof(out_pass));
        InterlockedExchange(&session->auth_cancelled, 1);
        return FALSE;
    }

    /* 若用户输入了 DOMAIN\user 且未单独填域，自动拆分以便 NLA/NTLM 正确解析 */
    const char* final_user = out_user;
    const char* final_domain = out_domain;
    char split_domain[256];
    memset(split_domain, 0, sizeof(split_domain));
    if (out_domain[0] == '\0') {
        const char* slash = strchr(out_user, '\\');
        if (slash && slash > out_user && slash[1] != '\0') {
            size_t dlen = (size_t)(slash - out_user);
            if (dlen < sizeof(split_domain)) {
                memcpy(split_domain, out_user, dlen);
                split_domain[dlen] = '\0';
                final_domain = split_domain;
                final_user = slash + 1;
            }
        }
    }

    free(*username);
    *username = _strdup(final_user);
    free(*domain);
    *domain = _strdup(final_domain);
    free(*password);
    *password = _strdup(out_pass);

    SecureZeroMemory(out_pass, sizeof(out_pass));
    return (*username != NULL && *domain != NULL && *password != NULL) ? TRUE : FALSE;
}

static DWORD dh_verify_cert_ex(
    freerdp* instance,
    const char* host,
    uint16_t port,
    const char* common_name,
    const char* subject,
    const char* issuer,
    const char* fingerprint,
    DWORD flags
) {
    (void)host; (void)port; (void)common_name;
    (void)subject; (void)issuer; (void)fingerprint; (void)flags;
    if (instance && instance->context && instance->context->settings &&
        !freerdp_settings_get_bool(instance->context->settings, FreeRDP_IgnoreCertificate)) {
        return 0;
    }
    /* 返回 2 = 仅本次会话信任（不污染全局 known_hosts2） */
    return 2;
}

static DWORD dh_verify_changed_cert_ex(
    freerdp* instance,
    const char* host,
    uint16_t port,
    const char* common_name,
    const char* subject,
    const char* issuer,
    const char* new_fingerprint,
    const char* old_subject,
    const char* old_issuer,
    const char* old_fingerprint,
    DWORD flags
) {
    (void)host; (void)port; (void)common_name;
    (void)subject; (void)issuer; (void)new_fingerprint;
    (void)old_subject; (void)old_issuer; (void)old_fingerprint; (void)flags;
    if (instance && instance->context && instance->context->settings &&
        !freerdp_settings_get_bool(instance->context->settings, FreeRDP_IgnoreCertificate)) {
        return 0;
    }
    return 2;
}

DhRdpSession* dh_rdp_create(const DhRdpCallbacks* callbacks) {
    DhRdpSession* s = (DhRdpSession*)calloc(1, sizeof(DhRdpSession));
    if (!s) return NULL;
    if (callbacks) {
        s->cb = *callbacks;
    }
    s->cmd_event = CreateEventA(NULL, FALSE, FALSE, NULL);
    s->drain_event = CreateEventA(NULL, TRUE, TRUE, NULL);
    if (!s->cmd_event || !s->drain_event) {
        if (s->cmd_event) CloseHandle(s->cmd_event);
        if (s->drain_event) CloseHandle(s->drain_event);
        free(s);
        return NULL;
    }
    InitializeCriticalSection(&s->state_lock);
    InitializeCriticalSection(&s->input_lock);
    InitializeCriticalSection(&s->cmd_lock);
    InitializeCriticalSection(&s->clip_lock);
    InitializeCriticalSection(&s->gdi_lock);
    return s;
}

int32_t dh_rdp_run_blocking(DhRdpSession* session, const DhRdpConfig* config) {
    if (!session || !config || !config->host) return -1;

    dh_freerdp_ensure_global_init();

    if (session->cb.on_state) {
        session->cb.on_state(session->cb.user_data, DH_RDP_STATE_CONNECTING, 0, NULL);
    }

    freerdp* instance = freerdp_new();
    if (!instance) {
        if (session->cb.on_state) {
            session->cb.on_state(session->cb.user_data, DH_RDP_STATE_FAILED, 0, "freerdp_new failed");
        }
        return -2;
    }

    instance->ContextSize = sizeof(DhRdpContext);
    instance->PreConnect = dh_pre_connect;
    instance->LoadChannels = freerdp_client_load_channels;
    instance->PostConnect = dh_post_connect;
    instance->PostDisconnect = dh_post_disconnect;
    instance->AuthenticateEx = dh_authenticate_ex;
    instance->VerifyCertificateEx = dh_verify_cert_ex;
    instance->VerifyChangedCertificateEx = dh_verify_changed_cert_ex;

    if (!freerdp_context_new(instance)) {
        freerdp_free(instance);
        if (session->cb.on_state) {
            session->cb.on_state(session->cb.user_data, DH_RDP_STATE_FAILED, 0, "freerdp_context_new failed");
        }
        return -3;
    }

    DhRdpContext* dh = (DhRdpContext*)instance->context;
    dh->owner = session;

    EnterCriticalSection(&session->state_lock);
    session->closing = FALSE;
    session->instance = instance;
    LeaveCriticalSection(&session->state_lock);

    rdpSettings* s = instance->context->settings;
    freerdp_settings_set_string(s, FreeRDP_ServerHostname, config->host);
    freerdp_settings_set_uint32(s, FreeRDP_ServerPort, config->port > 0 ? config->port : 3389);
    freerdp_settings_set_uint32(
        s,
        FreeRDP_TcpConnectTimeout,
        config->connect_timeout_ms > 0 ? config->connect_timeout_ms : 45000
    );

    BOOL has_user = (config->username && config->username[0]) ? TRUE : FALSE;
    BOOL has_domain = (config->domain && config->domain[0]) ? TRUE : FALSE;
    BOOL has_pass = (config->password && config->password[0]) ? TRUE : FALSE;
    session->explicit_empty_pass = (config->password != NULL && config->password[0] == '\0') ? TRUE : FALSE;
    session->used_explicit_empty_pass = FALSE;
    if (has_user) {
        if (!has_domain) {
            const char* slash = strchr(config->username, '\\');
            if (slash && slash > config->username && slash[1] != '\0') {
                size_t dlen = (size_t)(slash - config->username);
                char dom_buf[256];
                if (dlen < sizeof(dom_buf)) {
                    memcpy(dom_buf, config->username, dlen);
                    dom_buf[dlen] = '\0';
                    freerdp_settings_set_string(s, FreeRDP_Domain, dom_buf);
                    freerdp_settings_set_string(s, FreeRDP_Username, slash + 1);
                    has_domain = TRUE;
                } else {
                    freerdp_settings_set_string(s, FreeRDP_Username, config->username);
                }
            } else {
                freerdp_settings_set_string(s, FreeRDP_Username, config->username);
            }
        } else {
            freerdp_settings_set_string(s, FreeRDP_Username, config->username);
        }
    }
    if (config->domain && config->domain[0]) {
        freerdp_settings_set_string(s, FreeRDP_Domain, config->domain);
    }
    if (has_pass) {
        freerdp_settings_set_string(s, FreeRDP_Password, config->password);
    }

    /* 红线 #12：始终启用 NLA/CredSSP 与 TLS/RDP 自动协商（1:1 对齐系统 mstsc.exe 与老版 EnableCredSspSupport=true）。
     * 若未预先保存密码且目标要求 NLA，FreeRDP 3 会自动触发 AuthenticateEx 弹出应用内 Windows 凭据输入框；
     * 若目标关闭了 NLA，则自动协商 TLS/RDP 进入远端图形登录界面。 */
    freerdp_settings_set_bool(s, FreeRDP_NlaSecurity, TRUE);
    freerdp_settings_set_bool(s, FreeRDP_ExtSecurity, FALSE);
    freerdp_settings_set_bool(s, FreeRDP_Authentication, TRUE);
    freerdp_settings_set_bool(s, FreeRDP_TlsSecurity, TRUE);
    freerdp_settings_set_bool(s, FreeRDP_RdpSecurity, TRUE);
    freerdp_settings_set_bool(s, FreeRDP_IgnoreCertificate, config->ignore_certificate ? TRUE : FALSE);

    /* 分辨率、DPI 与画质（宽度 4 像素对齐，高度偶数对齐，符合 Windows RDP 限制） */
    uint32_t raw_w = config->width >= 200 ? (config->width > 8192 ? 8192 : config->width) : 1280;
    uint32_t raw_h = config->height >= 200 ? (config->height > 8192 ? 8192 : config->height) : 720;
    uint32_t w = raw_w & ~3u;
    if (w < 200) w = 200;
    uint32_t h = raw_h & ~1u;
    if (h < 200) h = 200;
    freerdp_settings_set_uint32(s, FreeRDP_DesktopWidth, w);
    freerdp_settings_set_uint32(s, FreeRDP_DesktopHeight, h);
    if (config->desktop_scale >= 100 && config->desktop_scale <= 500) {
        freerdp_settings_set_uint32(s, FreeRDP_DesktopScaleFactor, config->desktop_scale);
        freerdp_settings_set_uint32(s, FreeRDP_DeviceScaleFactor, 100);
    }
    freerdp_settings_set_uint32(s, FreeRDP_ColorDepth, config->color_depth ? config->color_depth : 32);
    freerdp_settings_set_uint32(s, FreeRDP_PerformanceFlags, config->performance_flags);
    freerdp_settings_set_bool(s, FreeRDP_BitmapCachePersistEnabled, config->bitmap_persistence ? TRUE : FALSE);
    freerdp_settings_set_bool(s, FreeRDP_ConsoleSession, config->console_session ? TRUE : FALSE);
    freerdp_settings_set_uint32(s, FreeRDP_KeyboardHook, config->keyboard_mode);

    /* 设备重定向：剪贴板、驱动器、打印机、智能卡、音频三模式、麦克风 */
    freerdp_settings_set_bool(s, FreeRDP_RedirectClipboard, config->redirect_clipboard ? TRUE : FALSE);
    if (config->redirect_clipboard) {
        freerdp_settings_set_uint32(s, FreeRDP_ClipboardFeatureMask, CLIPRDR_FLAG_DEFAULT_MASK);
    }
    BOOL any_device = (config->redirect_drives || config->redirect_printers || config->redirect_smartcards) ? TRUE : FALSE;
    freerdp_settings_set_bool(s, FreeRDP_DeviceRedirection, any_device);
    freerdp_settings_set_bool(s, FreeRDP_RedirectDrives, config->redirect_drives ? TRUE : FALSE);
    freerdp_settings_set_bool(s, FreeRDP_RedirectPrinters, config->redirect_printers ? TRUE : FALSE);
    freerdp_settings_set_bool(s, FreeRDP_RedirectSmartCards, config->redirect_smartcards ? TRUE : FALSE);

    /* 音频三模式：0=本地播放，1=远端播放，2=不播放 */
    if (config->redirect_audio == 0) {
        freerdp_settings_set_bool(s, FreeRDP_AudioPlayback, TRUE);
        freerdp_settings_set_bool(s, FreeRDP_RemoteConsoleAudio, FALSE);
    } else if (config->redirect_audio == 1) {
        freerdp_settings_set_bool(s, FreeRDP_AudioPlayback, FALSE);
        freerdp_settings_set_bool(s, FreeRDP_RemoteConsoleAudio, TRUE);
    } else {
        freerdp_settings_set_bool(s, FreeRDP_AudioPlayback, FALSE);
        freerdp_settings_set_bool(s, FreeRDP_RemoteConsoleAudio, FALSE);
    }
    freerdp_settings_set_bool(s, FreeRDP_AudioCapture, config->redirect_microphone ? TRUE : FALSE);

    /* RD Gateway (TSG)：优先使用网关专属凭据档案，未配置时回落复用目标主机凭据 */
    if (config->gateway_hostname && config->gateway_hostname[0]) {
        freerdp_settings_set_bool(s, FreeRDP_GatewayEnabled, TRUE);
        freerdp_settings_set_string(s, FreeRDP_GatewayHostname, config->gateway_hostname);
        freerdp_settings_set_uint32(s, FreeRDP_GatewayPort, config->gateway_port > 0 ? config->gateway_port : 443);
        BOOL has_gw_cred = (config->gateway_username && config->gateway_username[0]) ? TRUE : FALSE;
        BOOL has_gw_domain = (config->gateway_domain && config->gateway_domain[0]) ? TRUE : FALSE;
        if (has_gw_cred) {
            freerdp_settings_set_bool(s, FreeRDP_GatewayUseSameCredentials, FALSE);
            if (!has_gw_domain) {
                const char* slash = strchr(config->gateway_username, '\\');
                if (slash && slash > config->gateway_username && slash[1] != '\0') {
                    size_t dlen = (size_t)(slash - config->gateway_username);
                    char dom_buf[256];
                    if (dlen < sizeof(dom_buf)) {
                        memcpy(dom_buf, config->gateway_username, dlen);
                        dom_buf[dlen] = '\0';
                        freerdp_settings_set_string(s, FreeRDP_GatewayDomain, dom_buf);
                        freerdp_settings_set_string(s, FreeRDP_GatewayUsername, slash + 1);
                    } else {
                        freerdp_settings_set_string(s, FreeRDP_GatewayUsername, config->gateway_username);
                    }
                } else {
                    freerdp_settings_set_string(s, FreeRDP_GatewayUsername, config->gateway_username);
                }
            } else {
                freerdp_settings_set_string(s, FreeRDP_GatewayUsername, config->gateway_username);
            }
            if (has_gw_domain) {
                freerdp_settings_set_string(s, FreeRDP_GatewayDomain, config->gateway_domain);
            }
            if (config->gateway_password && config->gateway_password[0]) {
                freerdp_settings_set_string(s, FreeRDP_GatewayPassword, config->gateway_password);
            }
        } else {
            freerdp_settings_set_bool(s, FreeRDP_GatewayUseSameCredentials, TRUE);
        }
    }

    if (InterlockedCompareExchange(&session->stop_requested, 0, 0)) {
        dh_detach_and_drain_instance(session, instance);
        freerdp_context_free(instance);
        freerdp_free(instance);
        return 0;
    }

    if (!freerdp_connect(instance)) {
        uint32_t err = freerdp_get_last_error(instance->context);
        const char* err_name = freerdp_get_last_error_name(err);
        const char* err_str = freerdp_get_last_error_string(err);
        char err_buf[512];
        if (err != 0) {
            snprintf(
                err_buf,
                sizeof(err_buf),
                "%s [%s / 0x%08X]",
                (err_str && err_str[0]) ? err_str : "RDP connection failed",
                (err_name && err_name[0]) ? err_name : "UNKNOWN",
                err
            );
        } else {
            snprintf(err_buf, sizeof(err_buf), "RDP connection failed");
        }
        uint32_t reason = freerdp_error_info(instance);
        if (reason == 0 &&
            (InterlockedCompareExchange(&session->stop_requested, 0, 0) != 0 ||
             InterlockedCompareExchange(&session->auth_cancelled, 0, 0) != 0)) {
            /* 用户主动断开或取消凭据输入时补全标准原因码 1，避免误判为网络中断触发自动重连 */
            reason = 1;
            if (InterlockedCompareExchange(&session->auth_cancelled, 0, 0) != 0) {
                snprintf(err_buf, sizeof(err_buf), "Authentication cancelled");
            }
        }
        dh_detach_and_drain_instance(session, instance);
        if (session->cb.on_state) {
            session->cb.on_state(session->cb.user_data, DH_RDP_STATE_FAILED, reason, err_buf);
        }
        freerdp_context_free(instance);
        freerdp_free(instance);
        return -4;
    }

    while (!freerdp_shall_disconnect_context(instance->context) && !InterlockedCompareExchange(&session->stop_requested, 0, 0)) {
        dh_process_pending_commands(session, instance);

        HANDLE handles[MAXIMUM_WAIT_OBJECTS];
        DWORD count = freerdp_get_event_handles(instance->context, handles, MAXIMUM_WAIT_OBJECTS - 1);
        if (count == 0) {
            break;
        }
        if (session->cmd_event && count < MAXIMUM_WAIT_OBJECTS) {
            handles[count++] = session->cmd_event;
        }
        DWORD wait_res = WaitForMultipleObjects(count, handles, FALSE, 100);
        if (wait_res == WAIT_FAILED) {
            break;
        }
        if (InterlockedCompareExchange(&session->stop_requested, 0, 0)) {
            break;
        }
        dh_process_pending_commands(session, instance);
        if (!freerdp_check_event_handles(instance->context)) {
            break;
        }
    }

    uint32_t reason = freerdp_error_info(instance);
    if (reason == 0 && InterlockedCompareExchange(&session->stop_requested, 0, 0) != 0) {
        /* 用户主动断开时补全标准原因码 1，避免日志与上层误判为网络中断（原因码 0） */
        reason = 1;
    }

    /* 安全防 UAF：先置 closing=TRUE 并排空所有在途外部 FFI 调用，再安全释放 FreeRDP 实例 */
    dh_detach_and_drain_instance(session, instance);

    freerdp_disconnect(instance);
    freerdp_context_free(instance);
    freerdp_free(instance);

    if (session->cb.on_state) {
        session->cb.on_state(session->cb.user_data, DH_RDP_STATE_DISCONNECTED, reason, NULL);
    }
    return 0;
}

void dh_rdp_request_disconnect(DhRdpSession* session) {
    if (!session) return;
    InterlockedExchange(&session->stop_requested, 1);
    if (session->cmd_event) {
        SetEvent(session->cmd_event);
    }
    freerdp* inst = dh_try_enter_instance(session, FALSE);
    if (inst) {
        freerdp_abort_connect_context(inst->context);
        dh_leave_instance(session);
    }
}

void dh_rdp_destroy(DhRdpSession* session) {
    if (!session) return;
    dh_rdp_request_disconnect(session);
    EnterCriticalSection(&session->clip_lock);
    if (session->local_clip_utf8) {
        free(session->local_clip_utf8);
        session->local_clip_utf8 = NULL;
        session->local_clip_utf8_len = 0;
    }
    if (session->local_clip_utf16) {
        free(session->local_clip_utf16);
        session->local_clip_utf16 = NULL;
        session->local_clip_utf16_len = 0;
    }
    if (session->local_clip_dib) {
        free(session->local_clip_dib);
        session->local_clip_dib = NULL;
        session->local_clip_dib_len = 0;
    }
    session->local_clip_kind = 0;
    LeaveCriticalSection(&session->clip_lock);
    if (session->cmd_event) {
        CloseHandle(session->cmd_event);
        session->cmd_event = NULL;
    }
    if (session->drain_event) {
        CloseHandle(session->drain_event);
        session->drain_event = NULL;
    }
    DeleteCriticalSection(&session->gdi_lock);
    DeleteCriticalSection(&session->clip_lock);
    DeleteCriticalSection(&session->cmd_lock);
    DeleteCriticalSection(&session->input_lock);
    DeleteCriticalSection(&session->state_lock);
    free(session);
}

int32_t dh_rdp_set_clipboard_text(DhRdpSession* session, const char* utf8_text, size_t len) {
    if (!session || !utf8_text || !InterlockedCompareExchange(&session->connected, 0, 0)) return -1;
    int wlen = MultiByteToWideChar(CP_UTF8, 0, utf8_text, (int)len, NULL, 0);
    if (wlen <= 0) return -2;
    uint32_t byte_len = (uint32_t)((wlen + 1) * sizeof(WCHAR));
    uint8_t* wbuf = (uint8_t*)calloc(1, byte_len);
    char* u8buf = (char*)malloc(len + 1);
    if (!wbuf || !u8buf) {
        free(wbuf);
        free(u8buf);
        return -3;
    }
    MultiByteToWideChar(CP_UTF8, 0, utf8_text, (int)len, (WCHAR*)wbuf, wlen);
    memcpy(u8buf, utf8_text, len);
    u8buf[len] = '\0';

    EnterCriticalSection(&session->clip_lock);
    if (session->local_clip_utf8) {
        free(session->local_clip_utf8);
    }
    if (session->local_clip_utf16) {
        free(session->local_clip_utf16);
    }
    session->local_clip_utf8 = u8buf;
    session->local_clip_utf8_len = len;
    session->local_clip_utf16 = wbuf;
    session->local_clip_utf16_len = byte_len;
    session->local_clip_kind = 1;
    session->pending_clip_announce = TRUE;
    LeaveCriticalSection(&session->clip_lock);

    if (session->cmd_event) {
        SetEvent(session->cmd_event);
    }
    return 0;
}

int32_t dh_rdp_sync_local_clipboard(DhRdpSession* session) {
    if (!session || !InterlockedCompareExchange(&session->connected, 0, 0)) return -1;
    EnterCriticalSection(&session->clip_lock);
    session->local_clip_kind = 3;
    session->pending_clip_announce = TRUE;
    LeaveCriticalSection(&session->clip_lock);
    if (session->cmd_event) {
        SetEvent(session->cmd_event);
    }
    return 0;
}

int32_t dh_rdp_set_clipboard_dib(DhRdpSession* session, const uint8_t* dib_data, size_t len) {
    if (!session || !dib_data || len < 40 || len > 64u * 1024u * 1024u || !InterlockedCompareExchange(&session->connected, 0, 0)) {
        return -1;
    }
    uint8_t* dbuf = (uint8_t*)malloc(len);
    if (!dbuf) return -3;
    memcpy(dbuf, dib_data, len);

    EnterCriticalSection(&session->clip_lock);
    if (session->local_clip_dib) {
        free(session->local_clip_dib);
    }
    session->local_clip_dib = dbuf;
    session->local_clip_dib_len = (uint32_t)len;
    session->local_clip_kind = 2;
    session->pending_clip_announce = TRUE;
    LeaveCriticalSection(&session->clip_lock);

    if (session->cmd_event) {
        SetEvent(session->cmd_event);
    }
    return 0;
}

int32_t dh_rdp_send_mouse(DhRdpSession* session, uint16_t flags, uint16_t x, uint16_t y) {
    freerdp* inst = dh_try_enter_instance(session, TRUE);
    if (!inst) return -1;
    int32_t ok = -1;
    if (inst->context && inst->context->input) {
        EnterCriticalSection(&session->input_lock);
        ok = freerdp_input_send_mouse_event(inst->context->input, flags, x, y) ? 0 : -2;
        LeaveCriticalSection(&session->input_lock);
    }
    dh_leave_instance(session);
    return ok;
}

int32_t dh_rdp_send_key(DhRdpSession* session, uint16_t flags, uint16_t scancode) {
    freerdp* inst = dh_try_enter_instance(session, TRUE);
    if (!inst) return -1;
    int32_t ok = -1;
    if (inst->context && inst->context->input) {
        EnterCriticalSection(&session->input_lock);
        ok = freerdp_input_send_keyboard_event(inst->context->input, flags, (uint8_t)(scancode & 0xFF)) ? 0 : -2;
        LeaveCriticalSection(&session->input_lock);
    }
    dh_leave_instance(session);
    return ok;
}

int32_t dh_rdp_send_unicode(DhRdpSession* session, uint16_t flags, uint16_t codepoint) {
    freerdp* inst = dh_try_enter_instance(session, TRUE);
    if (!inst) return -1;
    int32_t ok = -1;
    if (inst->context && inst->context->input) {
        EnterCriticalSection(&session->input_lock);
        ok = freerdp_input_send_unicode_keyboard_event(inst->context->input, flags, codepoint) ? 0 : -2;
        LeaveCriticalSection(&session->input_lock);
    }
    dh_leave_instance(session);
    return ok;
}

int32_t dh_rdp_request_resize(
    DhRdpSession* session,
    uint32_t width,
    uint32_t height,
    uint32_t desktop_scale,
    uint32_t device_scale
) {
    if (!session || !InterlockedCompareExchange(&session->connected, 0, 0)) return -1;
    uint32_t clamped_w = (width < 200 ? 200 : (width > 8192 ? 8192 : width)) & ~3u;
    uint32_t clamped_h = (height < 200 ? 200 : (height > 8192 ? 8192 : height)) & ~1u;
    uint32_t clamped_desktop_scale = desktop_scale < 100 ? 100 : (desktop_scale > 500 ? 500 : desktop_scale);
    uint32_t clamped_device_scale = dh_quantize_device_scale(device_scale);

    EnterCriticalSection(&session->cmd_lock);
    session->pending_resize = TRUE;
    session->pending_resize_w = clamped_w;
    session->pending_resize_h = clamped_h;
    session->pending_resize_desktop_scale = clamped_desktop_scale;
    session->pending_resize_device_scale = clamped_device_scale;
    LeaveCriticalSection(&session->cmd_lock);

    if (session->cmd_event) {
        SetEvent(session->cmd_event);
    }
    return 0;
}

int32_t dh_rdp_capture_full_rgba(
    DhRdpSession* session,
    uint8_t** out_buf,
    uint32_t* out_w,
    uint32_t* out_h
) {
    if (!session || !out_buf || !out_w || !out_h) return -1;
    freerdp* inst = dh_try_enter_instance(session, TRUE);
    if (!inst) return -1;
    int32_t ok = -1;
    EnterCriticalSection(&session->gdi_lock);
    if (InterlockedCompareExchange(&session->connected, 0, 0) &&
        inst->context && inst->context->gdi) {
        rdpGdi* gdi = inst->context->gdi;
        if (gdi->primary_buffer && gdi->width > 0 && gdi->height > 0) {
            uint32_t w = (uint32_t)gdi->width;
            uint32_t h = (uint32_t)gdi->height;
            size_t row_bytes = (size_t)w * 4;
            uint8_t* copy = (uint8_t*)malloc(row_bytes * h);
            if (copy) {
                for (uint32_t y = 0; y < h; ++y) {
                    memcpy(copy + (size_t)y * row_bytes, gdi->primary_buffer + (size_t)y * (size_t)gdi->stride, row_bytes);
                }
                *out_buf = copy;
                *out_w = w;
                *out_h = h;
                ok = 0;
            }
        }
    }
    LeaveCriticalSection(&session->gdi_lock);
    dh_leave_instance(session);
    return ok;
}

void dh_rdp_free_buffer(uint8_t* buf) {
    free(buf);
}
