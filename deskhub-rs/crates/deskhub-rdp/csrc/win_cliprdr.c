/*
 * Native Windows CLIPRDR Bridge for DeskHub FreeRDP 3 Engine.
 *
 * Adapted cleanly from FreeRDP's Windows clipboard architecture (Apache-2.0) with:
 * - Multi-tab per-HWND state via GWLP_USERDATA (zero global static pointer conflicts)
 * - Bounded timeouts + shutdown event on every WaitForMultipleObjects (zero hang on disconnect)
 * - Full bidirectional Text, Image (CF_DIB / CF_DIBV5 / PNG), HTML/RTF, and File/Folder
 *   streaming (CB_STREAM_FILECLIP_ENABLED + CB_HUGE_FILE_SUPPORT_ENABLED + OLE IDataObject/IStream)
 * - Correct single format-ID mapping, EOF short-read handling, and 64-bit SetFilePointerEx.
 */

#ifdef _WIN32

#define CINTERFACE
#define COBJMACROS
#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif

#include "win_cliprdr.h"

#include <windows.h>
#include <shellapi.h>
#include <ole2.h>
#include <shlobj.h>
#include <strsafe.h>
#include <stdlib.h>
#include <string.h>

#define WM_DH_CLIP_OLE_SET      (WM_APP + 101)
#define WM_DH_CLIP_PUBLISH_FMT  (WM_APP + 102)
#define WM_DH_CLIP_ANNOUNCE     (WM_APP + 103)
#define WM_DH_CLIP_SHUTDOWN     (WM_APP + 104)

#define DH_CLIP_WAIT_MS         8000u

typedef struct DhFormatMapping {
    uint32_t remote_id;
    uint32_t local_id;
    WCHAR* name;
} DhFormatMapping;

typedef struct DhClipEnumFmt {
    IEnumFORMATETC iface;
    LONG ref_count;
    LONG index;
    LONG num_formats;
    FORMATETC* formats;
} DhClipEnumFmt;

typedef struct DhClipStream {
    IStream iface;
    LONG ref_count;
    ULONG list_index;
    ULARGE_INTEGER size;
    ULARGE_INTEGER offset;
    FILEDESCRIPTORW desc;
    DhWinCliprdr* clip;
} DhClipStream;

typedef struct DhClipDataObject {
    IDataObject iface;
    LONG ref_count;
    FORMATETC* formats;
    STGMEDIUM* mediums;
    ULONG num_formats;
    ULONG num_streams;
    IStream** streams;
    DhWinCliprdr* clip;
} DhClipDataObject;

struct DhWinCliprdr {
    CliprdrClientContext* context;
    CRITICAL_SECTION lock;
    CRITICAL_SECTION req_lock;

    volatile LONG closing;
    volatile LONG synced;
    volatile LONG next_stream_id;
    BOOL suppress_update;

    uint32_t server_caps;
    UINT cf_file_desc_w;
    UINT cf_file_contents;

    DhFormatMapping* mappings;
    size_t map_count;
    size_t map_cap;

    HWND hwnd;
    HANDLE thread;
    HANDLE ready_event;
    HANDLE shutdown_event;

    /* FormatData response synchronization */
    HANDLE data_event;
    HGLOBAL resp_hmem;
    BOOL resp_ok;

    /* FileContents response synchronization */
    HANDLE file_event;
    BYTE* resp_fdata;
    uint32_t resp_fsize;
    BOOL resp_fok;

    /* Active OLE file clipboard object owned on STA thread */
    IDataObject* data_obj;

    /* Local-to-remote copied file list snapshot */
    WCHAR** local_files;
    FILEDESCRIPTORW** local_descs;
    size_t local_file_count;
    size_t local_file_cap;

    /* Explicit override buffer for Web Workbench / manual push */
    uint32_t override_kind; /* 0=none, 1=CF_UNICODETEXT, 2=CF_DIB */
    uint8_t* override_buf;
    uint32_t override_len;
};

static BOOL dh_try_open_clipboard(HWND hwnd) {
    for (int i = 0; i < 12; ++i) {
        if (OpenClipboard(hwnd)) {
            return TRUE;
        }
        Sleep(10);
    }
    return FALSE;
}

static void dh_clear_mappings_locked(DhWinCliprdr* clip) {
    if (!clip || !clip->mappings) return;
    for (size_t i = 0; i < clip->map_count; ++i) {
        free(clip->mappings[i].name);
        clip->mappings[i].name = NULL;
    }
    clip->map_count = 0;
}

static void dh_clear_local_files_locked(DhWinCliprdr* clip) {
    if (!clip) return;
    if (clip->local_files) {
        for (size_t i = 0; i < clip->local_file_count; ++i) {
            free(clip->local_files[i]);
        }
        free(clip->local_files);
        clip->local_files = NULL;
    }
    if (clip->local_descs) {
        for (size_t i = 0; i < clip->local_file_count; ++i) {
            free(clip->local_descs[i]);
        }
        free(clip->local_descs);
        clip->local_descs = NULL;
    }
    clip->local_file_count = 0;
    clip->local_file_cap = 0;
}

static BOOL dh_has_remote_file_descriptor(DhWinCliprdr* clip) {
    BOOL found = FALSE;
    EnterCriticalSection(&clip->lock);
    for (size_t i = 0; i < clip->map_count; ++i) {
        if (clip->mappings[i].local_id == clip->cf_file_desc_w) {
            found = TRUE;
            break;
        }
    }
    LeaveCriticalSection(&clip->lock);
    return found;
}

static uint32_t dh_map_local_to_remote_id(DhWinCliprdr* clip, uint32_t local_id) {
    uint32_t remote = local_id;
    EnterCriticalSection(&clip->lock);
    for (size_t i = 0; i < clip->map_count; ++i) {
        if (clip->mappings[i].local_id == local_id) {
            remote = clip->mappings[i].remote_id;
            break;
        }
    }
    LeaveCriticalSection(&clip->lock);
    return remote;
}

/* Request remote format data synchronously (returns detached HGLOBAL owned by caller, or NULL). */
static HGLOBAL dh_request_remote_format_data(DhWinCliprdr* clip, uint32_t local_format_id) {
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return NULL;
    if (!clip->context || !clip->context->ClientFormatDataRequest) return NULL;

    uint32_t remote_id = dh_map_local_to_remote_id(clip, local_format_id);
    HGLOBAL out = NULL;

    EnterCriticalSection(&clip->req_lock);
    if (!InterlockedCompareExchange(&clip->closing, 0, 0)) {
        EnterCriticalSection(&clip->lock);
        if (clip->resp_hmem) {
            GlobalFree(clip->resp_hmem);
            clip->resp_hmem = NULL;
        }
        clip->resp_ok = FALSE;
        ResetEvent(clip->data_event);
        LeaveCriticalSection(&clip->lock);

        CLIPRDR_FORMAT_DATA_REQUEST req;
        memset(&req, 0, sizeof(req));
        req.common.msgType = CB_FORMAT_DATA_REQUEST;
        req.requestedFormatId = remote_id;

        if (clip->context->ClientFormatDataRequest(clip->context, &req) == CHANNEL_RC_OK) {
            HANDLE waits[2] = { clip->data_event, clip->shutdown_event };
            DWORD wr = WaitForMultipleObjects(2, waits, FALSE, DH_CLIP_WAIT_MS);
            if (wr == WAIT_OBJECT_0) {
                EnterCriticalSection(&clip->lock);
                if (clip->resp_ok && clip->resp_hmem) {
                    out = clip->resp_hmem;
                    clip->resp_hmem = NULL;
                }
                LeaveCriticalSection(&clip->lock);
            }
        }
    }
    LeaveCriticalSection(&clip->req_lock);
    return out;
}

/* Request remote file contents (SIZE or RANGE) synchronously. Caller frees *out_data. */
static BOOL dh_request_remote_file_contents(
    DhWinCliprdr* clip,
    uint32_t stream_id,
    uint32_t list_index,
    uint32_t dw_flags,
    uint64_t offset,
    uint32_t cb_requested,
    BYTE** out_data,
    uint32_t* out_size
) {
    if (!clip || !out_data || !out_size) return FALSE;
    *out_data = NULL;
    *out_size = 0;
    if (InterlockedCompareExchange(&clip->closing, 0, 0)) return FALSE;
    if (!clip->context || !clip->context->ClientFileContentsRequest) return FALSE;

    BOOL ok = FALSE;
    EnterCriticalSection(&clip->req_lock);
    if (!InterlockedCompareExchange(&clip->closing, 0, 0)) {
        EnterCriticalSection(&clip->lock);
        free(clip->resp_fdata);
        clip->resp_fdata = NULL;
        clip->resp_fsize = 0;
        clip->resp_fok = FALSE;
        ResetEvent(clip->file_event);
        LeaveCriticalSection(&clip->lock);

        CLIPRDR_FILE_CONTENTS_REQUEST req;
        memset(&req, 0, sizeof(req));
        req.common.msgType = CB_FILECONTENTS_REQUEST;
        req.streamId = stream_id;
        req.listIndex = list_index;
        req.dwFlags = dw_flags;
        req.nPositionLow = (UINT32)(offset & 0xFFFFFFFFu);
        req.nPositionHigh = (UINT32)((offset >> 32) & 0xFFFFFFFFu);
        req.cbRequested = cb_requested;
        req.haveClipDataId = FALSE;

        if (clip->context->ClientFileContentsRequest(clip->context, &req) == CHANNEL_RC_OK) {
            HANDLE waits[2] = { clip->file_event, clip->shutdown_event };
            DWORD wr = WaitForMultipleObjects(2, waits, FALSE, DH_CLIP_WAIT_MS);
            if (wr == WAIT_OBJECT_0) {
                EnterCriticalSection(&clip->lock);
                if (clip->resp_fok && clip->resp_fsize <= cb_requested) {
                    *out_data = clip->resp_fdata;
                    *out_size = clip->resp_fsize;
                    clip->resp_fdata = NULL;
                    clip->resp_fsize = 0;
                    ok = TRUE;
                } else {
                    free(clip->resp_fdata);
                    clip->resp_fdata = NULL;
                    clip->resp_fsize = 0;
                }
                LeaveCriticalSection(&clip->lock);
            }
        }
    }
    LeaveCriticalSection(&clip->req_lock);
    return ok;
}

/* ============================================================================
 * COM IStream (remote-to-local file chunk reader for Windows Explorer paste)
 * ============================================================================ */

static void dh_stream_delete(DhClipStream* s) {
    if (!s) return;
    free(s->iface.lpVtbl);
    free(s);
}

static HRESULT STDMETHODCALLTYPE dh_stream_qi(IStream* This, REFIID riid, void** ppv) {
    if (!ppv) return E_INVALIDARG;
    if (IsEqualIID(riid, &IID_IStream) || IsEqualIID(riid, &IID_IUnknown)) {
        IStream_AddRef(This);
        *ppv = This;
        return S_OK;
    }
    *ppv = NULL;
    return E_NOINTERFACE;
}

static ULONG STDMETHODCALLTYPE dh_stream_addref(IStream* This) {
    DhClipStream* s = (DhClipStream*)This;
    return s ? (ULONG)InterlockedIncrement(&s->ref_count) : 0;
}

static ULONG STDMETHODCALLTYPE dh_stream_release(IStream* This) {
    DhClipStream* s = (DhClipStream*)This;
    if (!s) return 0;
    LONG c = InterlockedDecrement(&s->ref_count);
    if (c == 0) dh_stream_delete(s);
    return (ULONG)c;
}

static HRESULT STDMETHODCALLTYPE dh_stream_read(IStream* This, void* pv, ULONG cb, ULONG* pcbRead) {
    DhClipStream* s = (DhClipStream*)This;
    if (!s || !pv) return E_INVALIDARG;
    if (pcbRead) *pcbRead = 0;
    if (cb == 0) return S_OK;
    if (s->offset.QuadPart >= s->size.QuadPart) {
        return S_FALSE;
    }

    ULONG total_read = 0;
    BYTE* dst = (BYTE*)pv;
    while (total_read < cb && s->offset.QuadPart < s->size.QuadPart) {
        uint64_t remaining_file = s->size.QuadPart - s->offset.QuadPart;
        uint64_t remaining_buf = (uint64_t)(cb - total_read);
        uint64_t want = (remaining_file < remaining_buf) ? remaining_file : remaining_buf;
        uint32_t to_read = (want > 524288u) ? 524288u : (uint32_t)want;

        BYTE* data = NULL;
        uint32_t got = 0;
        uint32_t sid = (uint32_t)InterlockedIncrement(&s->clip->next_stream_id);
        if (!dh_request_remote_file_contents(
                s->clip,
                sid,
                s->list_index,
                FILECONTENTS_RANGE,
                s->offset.QuadPart,
                to_read,
                &data,
                &got)) {
            if (pcbRead) *pcbRead = total_read;
            return E_FAIL;
        }
        if (got > to_read) {
            free(data);
            if (pcbRead) *pcbRead = total_read;
            return E_FAIL;
        }
        if (data && got > 0) {
            memcpy(dst + total_read, data, got);
            total_read += got;
            s->offset.QuadPart += got;
        }
        free(data);
        if (got == 0) {
            break;
        }
    }
    if (pcbRead) *pcbRead = total_read;
    return (total_read < cb) ? S_FALSE : S_OK;
}

static HRESULT STDMETHODCALLTYPE dh_stream_write(IStream* T, const void* pv, ULONG cb, ULONG* pw) {
    (void)T; (void)pv; (void)cb; (void)pw;
    return STG_E_ACCESSDENIED;
}

static HRESULT STDMETHODCALLTYPE dh_stream_seek(
    IStream* This, LARGE_INTEGER move, DWORD origin, ULARGE_INTEGER* new_pos
) {
    DhClipStream* s = (DhClipStream*)This;
    if (!s) return E_INVALIDARG;
    int64_t base = 0;
    switch (origin) {
        case STREAM_SEEK_SET: base = 0; break;
        case STREAM_SEEK_CUR: base = (int64_t)s->offset.QuadPart; break;
        case STREAM_SEEK_END: base = (int64_t)s->size.QuadPart; break;
        default: return E_INVALIDARG;
    }
    int64_t next = base + move.QuadPart;
    if (next < 0 || (uint64_t)next > s->size.QuadPart) return STG_E_INVALIDFUNCTION;
    s->offset.QuadPart = (uint64_t)next;
    if (new_pos) new_pos->QuadPart = s->offset.QuadPart;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE dh_stream_setsize(IStream* T, ULARGE_INTEGER sz) {
    (void)T; (void)sz; return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_stream_copyto(
    IStream* T, IStream* p, ULARGE_INTEGER cb, ULARGE_INTEGER* pr, ULARGE_INTEGER* pw
) {
    (void)T; (void)p; (void)cb; (void)pr; (void)pw; return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_stream_commit(IStream* T, DWORD f) { (void)T; (void)f; return E_NOTIMPL; }
static HRESULT STDMETHODCALLTYPE dh_stream_revert(IStream* T) { (void)T; return E_NOTIMPL; }
static HRESULT STDMETHODCALLTYPE dh_stream_lock(IStream* T, ULARGE_INTEGER a, ULARGE_INTEGER b, DWORD c) {
    (void)T; (void)a; (void)b; (void)c; return E_NOTIMPL;
}
static HRESULT STDMETHODCALLTYPE dh_stream_unlock(IStream* T, ULARGE_INTEGER a, ULARGE_INTEGER b, DWORD c) {
    (void)T; (void)a; (void)b; (void)c; return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_stream_stat(IStream* This, STATSTG* st, DWORD flag) {
    DhClipStream* s = (DhClipStream*)This;
    if (!s) return E_INVALIDARG;
    if (!st) return STG_E_INVALIDPOINTER;
    ZeroMemory(st, sizeof(*st));
    if (flag != STATFLAG_NONAME && flag != STATFLAG_DEFAULT) {
        return STG_E_INVALIDFLAG;
    }
    if (flag == STATFLAG_DEFAULT) {
        size_t wlen = wcslen(s->desc.cFileName) + 1;
        WCHAR* name_copy = (WCHAR*)CoTaskMemAlloc(wlen * sizeof(WCHAR));
        if (!name_copy) return STG_E_INSUFFICIENTMEMORY;
        memcpy(name_copy, s->desc.cFileName, wlen * sizeof(WCHAR));
        st->pwcsName = name_copy;
    }
    st->cbSize = s->size;
    st->grfLocksSupported = LOCK_EXCLUSIVE;
    st->grfMode = GENERIC_READ;
    st->type = STGTY_STREAM;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE dh_stream_clone(IStream* T, IStream** pp) { (void)T; (void)pp; return E_NOTIMPL; }

static DhClipStream* dh_stream_new(ULONG index, DhWinCliprdr* clip, const FILEDESCRIPTORW* dsc) {
    DhClipStream* s = (DhClipStream*)calloc(1, sizeof(DhClipStream));
    if (!s) return NULL;
    s->iface.lpVtbl = (IStreamVtbl*)calloc(1, sizeof(IStreamVtbl));
    if (!s->iface.lpVtbl) {
        free(s);
        return NULL;
    }
    s->iface.lpVtbl->QueryInterface = dh_stream_qi;
    s->iface.lpVtbl->AddRef = dh_stream_addref;
    s->iface.lpVtbl->Release = dh_stream_release;
    s->iface.lpVtbl->Read = dh_stream_read;
    s->iface.lpVtbl->Write = dh_stream_write;
    s->iface.lpVtbl->Seek = dh_stream_seek;
    s->iface.lpVtbl->SetSize = dh_stream_setsize;
    s->iface.lpVtbl->CopyTo = dh_stream_copyto;
    s->iface.lpVtbl->Commit = dh_stream_commit;
    s->iface.lpVtbl->Revert = dh_stream_revert;
    s->iface.lpVtbl->LockRegion = dh_stream_lock;
    s->iface.lpVtbl->UnlockRegion = dh_stream_unlock;
    s->iface.lpVtbl->Stat = dh_stream_stat;
    s->iface.lpVtbl->Clone = dh_stream_clone;

    s->ref_count = 1;
    s->list_index = index;
    s->clip = clip;
    s->desc = *dsc;
    s->offset.QuadPart = 0;

    BOOL is_dir = ((dsc->dwFlags & FD_ATTRIBUTES) && (dsc->dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY));
    if (!is_dir && ((dsc->dwFlags & FD_FILESIZE) == 0)) {
        BYTE* sz_data = NULL;
        uint32_t sz_len = 0;
        uint32_t sid = (uint32_t)InterlockedIncrement(&clip->next_stream_id);
        if (!dh_request_remote_file_contents(
                clip, sid, index, FILECONTENTS_SIZE, 0, 8, &sz_data, &sz_len) ||
            !sz_data || sz_len < 8) {
            free(sz_data);
            dh_stream_delete(s);
            return NULL;
        }
        uint64_t fsz = 0;
        memcpy(&fsz, sz_data, 8);
        free(sz_data);
        s->size.QuadPart = fsz;
    } else {
        s->size.QuadPart = ((uint64_t)dsc->nFileSizeHigh << 32) | (uint64_t)dsc->nFileSizeLow;
    }
    return s;
}

/* ============================================================================
 * COM IEnumFORMATETC & IDataObject (for OLE file transfer to local Explorer)
 * ============================================================================ */

static void dh_fmt_deep_copy(FORMATETC* dst, const FORMATETC* src) {
    *dst = *src;
    if (src->ptd) {
        dst->ptd = (DVTARGETDEVICE*)CoTaskMemAlloc(sizeof(DVTARGETDEVICE));
        if (dst->ptd) *dst->ptd = *src->ptd;
    }
}

static void dh_enum_delete(DhClipEnumFmt* e) {
    if (!e) return;
    free(e->iface.lpVtbl);
    if (e->formats) {
        for (LONG i = 0; i < e->num_formats; ++i) {
            if (e->formats[i].ptd) CoTaskMemFree(e->formats[i].ptd);
        }
        free(e->formats);
    }
    free(e);
}

static HRESULT STDMETHODCALLTYPE dh_enum_qi(IEnumFORMATETC* This, REFIID riid, void** ppv) {
    if (!ppv) return E_INVALIDARG;
    if (IsEqualIID(riid, &IID_IEnumFORMATETC) || IsEqualIID(riid, &IID_IUnknown)) {
        IEnumFORMATETC_AddRef(This);
        *ppv = This;
        return S_OK;
    }
    *ppv = NULL;
    return E_NOINTERFACE;
}

static ULONG STDMETHODCALLTYPE dh_enum_addref(IEnumFORMATETC* This) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    return e ? (ULONG)InterlockedIncrement(&e->ref_count) : 0;
}

static ULONG STDMETHODCALLTYPE dh_enum_release(IEnumFORMATETC* This) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    if (!e) return 0;
    LONG c = InterlockedDecrement(&e->ref_count);
    if (c == 0) dh_enum_delete(e);
    return (ULONG)c;
}

static HRESULT STDMETHODCALLTYPE dh_enum_next(
    IEnumFORMATETC* This, ULONG celt, FORMATETC* rgelt, ULONG* fetched
) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    if (!e || !celt || !rgelt) return E_INVALIDARG;
    ULONG n = 0;
    while (e->index < e->num_formats && n < celt) {
        dh_fmt_deep_copy(&rgelt[n++], &e->formats[e->index++]);
    }
    if (fetched) *fetched = n;
    return (n == celt) ? S_OK : S_FALSE;
}

static HRESULT STDMETHODCALLTYPE dh_enum_skip(IEnumFORMATETC* This, ULONG celt) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    if (!e) return E_INVALIDARG;
    if (e->index + (LONG)celt > e->num_formats) return S_FALSE;
    e->index += (LONG)celt;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE dh_enum_reset(IEnumFORMATETC* This) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    if (!e) return E_INVALIDARG;
    e->index = 0;
    return S_OK;
}

static DhClipEnumFmt* dh_enum_new(ULONG count, const FORMATETC* fmts);

static HRESULT STDMETHODCALLTYPE dh_enum_clone(IEnumFORMATETC* This, IEnumFORMATETC** pp) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)This;
    if (!e || !pp) return E_INVALIDARG;
    DhClipEnumFmt* copy = dh_enum_new((ULONG)e->num_formats, e->formats);
    if (!copy) return E_OUTOFMEMORY;
    copy->index = e->index;
    *pp = (IEnumFORMATETC*)copy;
    return S_OK;
}

static DhClipEnumFmt* dh_enum_new(ULONG count, const FORMATETC* fmts) {
    DhClipEnumFmt* e = (DhClipEnumFmt*)calloc(1, sizeof(DhClipEnumFmt));
    if (!e) return NULL;
    e->iface.lpVtbl = (IEnumFORMATETCVtbl*)calloc(1, sizeof(IEnumFORMATETCVtbl));
    if (!e->iface.lpVtbl) {
        free(e);
        return NULL;
    }
    e->iface.lpVtbl->QueryInterface = dh_enum_qi;
    e->iface.lpVtbl->AddRef = dh_enum_addref;
    e->iface.lpVtbl->Release = dh_enum_release;
    e->iface.lpVtbl->Next = dh_enum_next;
    e->iface.lpVtbl->Skip = dh_enum_skip;
    e->iface.lpVtbl->Reset = dh_enum_reset;
    e->iface.lpVtbl->Clone = dh_enum_clone;
    e->ref_count = 1;
    e->num_formats = (LONG)count;
    if (count > 0 && fmts) {
        e->formats = (FORMATETC*)calloc(count, sizeof(FORMATETC));
        if (!e->formats) {
            dh_enum_delete(e);
            return NULL;
        }
        for (ULONG i = 0; i < count; ++i) {
            dh_fmt_deep_copy(&e->formats[i], &fmts[i]);
        }
    }
    return e;
}

static void dh_do_release_streams(DhClipDataObject* obj) {
    if (!obj) return;
    if (obj->streams) {
        for (ULONG i = 0; i < obj->num_streams; ++i) {
            if (obj->streams[i]) IStream_Release(obj->streams[i]);
        }
        free(obj->streams);
        obj->streams = NULL;
    }
    obj->num_streams = 0;
}

static void dh_do_delete(DhClipDataObject* obj) {
    if (!obj) return;
    dh_do_release_streams(obj);
    free(obj->iface.lpVtbl);
    free(obj->formats);
    free(obj->mediums);
    free(obj);
}

static LONG dh_do_lookup(DhClipDataObject* obj, const FORMATETC* fmt) {
    if (!obj || !fmt) return -1;
    for (ULONG i = 0; i < obj->num_formats; ++i) {
        if ((fmt->tymed & obj->formats[i].tymed) &&
            fmt->cfFormat == obj->formats[i].cfFormat &&
            (fmt->dwAspect & obj->formats[i].dwAspect)) {
            return (LONG)i;
        }
    }
    return -1;
}

static HRESULT STDMETHODCALLTYPE dh_do_qi(IDataObject* This, REFIID riid, void** ppv) {
    if (!ppv) return E_INVALIDARG;
    if (IsEqualIID(riid, &IID_IDataObject) || IsEqualIID(riid, &IID_IUnknown)) {
        IDataObject_AddRef(This);
        *ppv = This;
        return S_OK;
    }
    *ppv = NULL;
    return E_NOINTERFACE;
}

static ULONG STDMETHODCALLTYPE dh_do_addref(IDataObject* This) {
    DhClipDataObject* o = (DhClipDataObject*)This;
    return o ? (ULONG)InterlockedIncrement(&o->ref_count) : 0;
}

static ULONG STDMETHODCALLTYPE dh_do_release(IDataObject* This) {
    DhClipDataObject* o = (DhClipDataObject*)This;
    if (!o) return 0;
    LONG c = InterlockedDecrement(&o->ref_count);
    if (c == 0) dh_do_delete(o);
    return (ULONG)c;
}

static HRESULT STDMETHODCALLTYPE dh_do_getdata(
    IDataObject* This, FORMATETC* fmt, STGMEDIUM* med
) {
    DhClipDataObject* obj = (DhClipDataObject*)This;
    if (!obj || !fmt || !med || !obj->clip) return E_INVALIDARG;
    LONG idx = dh_do_lookup(obj, fmt);
    if (idx < 0) return DV_E_FORMATETC;

    DhWinCliprdr* clip = obj->clip;
    med->tymed = obj->formats[idx].tymed;
    med->pUnkForRelease = NULL;

    if (obj->formats[idx].cfFormat == clip->cf_file_desc_w) {
        HGLOBAL hmem = dh_request_remote_format_data(clip, clip->cf_file_desc_w);
        if (!hmem) return E_UNEXPECTED;

        FILEGROUPDESCRIPTORW* fgd = (FILEGROUPDESCRIPTORW*)GlobalLock(hmem);
        if (!fgd) {
            GlobalFree(hmem);
            return E_UNEXPECTED;
        }
        dh_do_release_streams(obj);
        ULONG count = fgd->cItems;
        BOOL ok = TRUE;
        if (count > 0) {
            obj->streams = (IStream**)calloc(count, sizeof(IStream*));
            if (!obj->streams) {
                ok = FALSE;
            } else {
                for (ULONG i = 0; i < count; ++i) {
                    DhClipStream* st = dh_stream_new(i, clip, &fgd->fgd[i]);
                    if (!st) {
                        ok = FALSE;
                        break;
                    }
                    obj->streams[i] = (IStream*)st;
                    obj->num_streams++;
                }
            }
        }
        GlobalUnlock(hmem);
        if (!ok) {
            dh_do_release_streams(obj);
            GlobalFree(hmem);
            return E_OUTOFMEMORY;
        }
        med->hGlobal = hmem;
        return S_OK;
    }

    if (obj->formats[idx].cfFormat == clip->cf_file_contents) {
        if (fmt->lindex >= 0 && (ULONG)fmt->lindex < obj->num_streams) {
            med->pstm = obj->streams[fmt->lindex];
            IStream_AddRef(obj->streams[fmt->lindex]);
            return S_OK;
        }
        return E_INVALIDARG;
    }

    return E_UNEXPECTED;
}

static HRESULT STDMETHODCALLTYPE dh_do_getdatahere(IDataObject* T, FORMATETC* f, STGMEDIUM* m) {
    (void)T; (void)f; (void)m; return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_do_querygetdata(IDataObject* This, FORMATETC* fmt) {
    DhClipDataObject* obj = (DhClipDataObject*)This;
    if (!obj || !fmt) return E_INVALIDARG;
    return (dh_do_lookup(obj, fmt) >= 0) ? S_OK : DV_E_FORMATETC;
}

static HRESULT STDMETHODCALLTYPE dh_do_canonical(IDataObject* T, FORMATETC* i, FORMATETC* o) {
    (void)T; (void)i;
    if (!o) return E_INVALIDARG;
    o->ptd = NULL;
    return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_do_setdata(IDataObject* T, FORMATETC* f, STGMEDIUM* m, BOOL r) {
    (void)T; (void)f; (void)m; (void)r; return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE dh_do_enumfmt(IDataObject* This, DWORD dir, IEnumFORMATETC** pp) {
    DhClipDataObject* obj = (DhClipDataObject*)This;
    if (!obj || !pp) return E_INVALIDARG;
    if (dir != DATADIR_GET) return E_NOTIMPL;
    DhClipEnumFmt* e = dh_enum_new(obj->num_formats, obj->formats);
    if (!e) return E_OUTOFMEMORY;
    *pp = (IEnumFORMATETC*)e;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE dh_do_dadvise(IDataObject* T, FORMATETC* f, DWORD a, IAdviseSink* s, DWORD* c) {
    (void)T; (void)f; (void)a; (void)s; (void)c; return OLE_E_ADVISENOTSUPPORTED;
}
static HRESULT STDMETHODCALLTYPE dh_do_dunadvise(IDataObject* T, DWORD c) {
    (void)T; (void)c; return OLE_E_ADVISENOTSUPPORTED;
}
static HRESULT STDMETHODCALLTYPE dh_do_enumdadvise(IDataObject* T, IEnumSTATDATA** pp) {
    (void)T; (void)pp; return OLE_E_ADVISENOTSUPPORTED;
}

static IDataObject* dh_create_file_data_object(DhWinCliprdr* clip) {
    DhClipDataObject* obj = (DhClipDataObject*)calloc(1, sizeof(DhClipDataObject));
    if (!obj) return NULL;
    obj->iface.lpVtbl = (IDataObjectVtbl*)calloc(1, sizeof(IDataObjectVtbl));
    obj->formats = (FORMATETC*)calloc(2, sizeof(FORMATETC));
    obj->mediums = (STGMEDIUM*)calloc(2, sizeof(STGMEDIUM));
    if (!obj->iface.lpVtbl || !obj->formats || !obj->mediums) {
        dh_do_delete(obj);
        return NULL;
    }
    obj->iface.lpVtbl->QueryInterface = dh_do_qi;
    obj->iface.lpVtbl->AddRef = dh_do_addref;
    obj->iface.lpVtbl->Release = dh_do_release;
    obj->iface.lpVtbl->GetData = dh_do_getdata;
    obj->iface.lpVtbl->GetDataHere = dh_do_getdatahere;
    obj->iface.lpVtbl->QueryGetData = dh_do_querygetdata;
    obj->iface.lpVtbl->GetCanonicalFormatEtc = dh_do_canonical;
    obj->iface.lpVtbl->SetData = dh_do_setdata;
    obj->iface.lpVtbl->EnumFormatEtc = dh_do_enumfmt;
    obj->iface.lpVtbl->DAdvise = dh_do_dadvise;
    obj->iface.lpVtbl->DUnadvise = dh_do_dunadvise;
    obj->iface.lpVtbl->EnumDAdvise = dh_do_enumdadvise;

    obj->formats[0].cfFormat = (CLIPFORMAT)clip->cf_file_desc_w;
    obj->formats[0].dwAspect = DVASPECT_CONTENT;
    obj->formats[0].lindex = -1;
    obj->formats[0].tymed = TYMED_HGLOBAL;
    obj->mediums[0].tymed = TYMED_HGLOBAL;

    obj->formats[1].cfFormat = (CLIPFORMAT)clip->cf_file_contents;
    obj->formats[1].dwAspect = DVASPECT_CONTENT;
    obj->formats[1].lindex = -1;
    obj->formats[1].tymed = TYMED_ISTREAM;
    obj->mediums[1].tymed = TYMED_ISTREAM;

    obj->ref_count = 1;
    obj->num_formats = 2;
    obj->clip = clip;
    return (IDataObject*)obj;
}

/* ============================================================================
 * Local-to-remote file enumeration & chunk streaming
 * ============================================================================ */

static BOOL dh_local_files_ensure_cap(DhWinCliprdr* clip) {
    if (clip->local_file_count < clip->local_file_cap) return TRUE;
    size_t next = (clip->local_file_cap == 0) ? 16 : clip->local_file_cap * 2;
    WCHAR** nf = (WCHAR**)realloc(clip->local_files, next * sizeof(WCHAR*));
    FILEDESCRIPTORW** nd = (FILEDESCRIPTORW**)realloc(clip->local_descs, next * sizeof(FILEDESCRIPTORW*));
    if (!nf || !nd) {
        if (nf) clip->local_files = nf;
        if (nd) clip->local_descs = nd;
        return FALSE;
    }
    clip->local_files = nf;
    clip->local_descs = nd;
    clip->local_file_cap = next;
    return TRUE;
}

static BOOL dh_local_files_add(DhWinCliprdr* clip, const WCHAR* full_path, size_t prefix_len) {
    if (!dh_local_files_ensure_cap(clip)) return FALSE;
    DWORD attrs = GetFileAttributesW(full_path);
    if (attrs == INVALID_FILE_ATTRIBUTES) return FALSE;

    FILEDESCRIPTORW* fd = (FILEDESCRIPTORW*)calloc(1, sizeof(FILEDESCRIPTORW));
    WCHAR* path_copy = _wcsdup(full_path);
    if (!fd || !path_copy) {
        free(fd);
        free(path_copy);
        return FALSE;
    }
    fd->dwFlags = FD_ATTRIBUTES | FD_PROGRESSUI;
    fd->dwFileAttributes = attrs;

    HANDLE hf = CreateFileW(
        full_path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
        NULL
    );
    if (hf != INVALID_HANDLE_VALUE) {
        if (GetFileTime(hf, NULL, NULL, &fd->ftLastWriteTime)) {
            fd->dwFlags |= FD_WRITESTIME;
        }
        if ((attrs & FILE_ATTRIBUTE_DIRECTORY) == 0) {
            LARGE_INTEGER sz;
            if (GetFileSizeEx(hf, &sz)) {
                fd->nFileSizeLow = sz.LowPart;
                fd->nFileSizeHigh = (DWORD)sz.HighPart;
                fd->dwFlags |= FD_FILESIZE;
            }
        }
        CloseHandle(hf);
    }
    StringCchCopyW(fd->cFileName, ARRAYSIZE(fd->cFileName), full_path + prefix_len);

    clip->local_files[clip->local_file_count] = path_copy;
    clip->local_descs[clip->local_file_count] = fd;
    clip->local_file_count++;
    return TRUE;
}

static void dh_local_files_walk_dir(DhWinCliprdr* clip, const WCHAR* dir, size_t prefix_len) {
    WCHAR spec[MAX_PATH * 2];
    if (FAILED(StringCchPrintfW(spec, ARRAYSIZE(spec), L"%s\\*", dir))) return;
    WIN32_FIND_DATAW ffd;
    HANDLE hf = FindFirstFileW(spec, &ffd);
    if (hf == INVALID_HANDLE_VALUE) return;
    do {
        if (wcscmp(ffd.cFileName, L".") == 0 || wcscmp(ffd.cFileName, L"..") == 0) continue;
        WCHAR child[MAX_PATH * 2];
        if (FAILED(StringCchPrintfW(child, ARRAYSIZE(child), L"%s\\%s", dir, ffd.cFileName))) continue;
        if (dh_local_files_add(clip, child, prefix_len)) {
            if ((ffd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0) {
                dh_local_files_walk_dir(clip, child, prefix_len);
            }
        }
    } while (FindNextFileW(hf, &ffd));
    FindClose(hf);
}

static BOOL dh_build_local_file_group_descriptor(DhWinCliprdr* clip, BYTE** out_buf, uint32_t* out_len) {
    *out_buf = NULL;
    *out_len = 0;

    if (!dh_try_open_clipboard(NULL)) return FALSE;
    HANDLE hdrop = GetClipboardData(CF_HDROP);
    if (!hdrop) {
        CloseClipboard();
        return FALSE;
    }

    UINT count = DragQueryFileW((HDROP)hdrop, 0xFFFFFFFFu, NULL, 0);
    EnterCriticalSection(&clip->lock);
    dh_clear_local_files_locked(clip);

    for (UINT i = 0; i < count; ++i) {
        WCHAR path[MAX_PATH * 2];
        UINT n = DragQueryFileW((HDROP)hdrop, i, path, ARRAYSIZE(path));
        if (n == 0 || n >= ARRAYSIZE(path)) continue;
        size_t sep = n;
        while (sep > 0 && path[sep - 1] != L'\\') sep--;
        if (dh_local_files_add(clip, path, sep)) {
            DWORD attrs = GetFileAttributesW(path);
            if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY)) {
                dh_local_files_walk_dir(clip, path, sep);
            }
        }
    }
    CloseClipboard();

    size_t n_items = clip->local_file_count;
    if (n_items > 0) {
        size_t bytes = sizeof(UINT) + n_items * sizeof(FILEDESCRIPTORW);
        FILEGROUPDESCRIPTORW* fgd = (FILEGROUPDESCRIPTORW*)calloc(1, bytes);
        if (fgd) {
            fgd->cItems = (UINT)n_items;
            for (size_t i = 0; i < n_items; ++i) {
                fgd->fgd[i] = *clip->local_descs[i];
            }
            *out_buf = (BYTE*)fgd;
            *out_len = (uint32_t)bytes;
        }
    }
    LeaveCriticalSection(&clip->lock);
    return (*out_buf != NULL);
}

/* ============================================================================
 * Announce local clipboard format list to remote RDP server
 * ============================================================================ */

static UINT dh_send_local_format_list(DhWinCliprdr* clip) {
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return CHANNEL_RC_OK;
    if (!clip->context || !clip->context->ClientFormatList) return CHANNEL_RC_OK;

    /* Clear any web/manual override whenever the real OS clipboard updates */
    EnterCriticalSection(&clip->lock);
    if (clip->override_buf) {
        free(clip->override_buf);
        clip->override_buf = NULL;
        clip->override_len = 0;
        clip->override_kind = 0;
    }
    LeaveCriticalSection(&clip->lock);

    CLIPRDR_FORMAT* formats = NULL;
    uint32_t num_formats = 0;

    if (dh_try_open_clipboard(clip->hwnd)) {
        int raw_count = CountClipboardFormats();
        uint32_t cap = (raw_count > 0 ? (uint32_t)raw_count : 0) + 4;
        formats = (CLIPRDR_FORMAT*)calloc(cap, sizeof(CLIPRDR_FORMAT));
        if (formats) {
            if (IsClipboardFormatAvailable(CF_HDROP)) {
                formats[num_formats++].formatId = clip->cf_file_desc_w;
                formats[num_formats++].formatId = clip->cf_file_contents;
            } else {
                UINT fid = 0;
                while ((fid = EnumClipboardFormats(fid)) != 0 && num_formats < cap) {
                    /* Skip private GDI handle formats that cannot cross machines */
                    if (fid == CF_BITMAP || fid == CF_METAFILEPICT || fid == CF_ENHMETAFILE ||
                        fid == CF_PALETTE || fid == CF_OWNERDISPLAY) {
                        continue;
                    }
                    formats[num_formats++].formatId = fid;
                }
            }
        }
        CloseClipboard();
    }

    char name_buf[512];
    for (uint32_t i = 0; i < num_formats; ++i) {
        if (formats[i].formatId >= 0xC000u) {
            if (GetClipboardFormatNameA(formats[i].formatId, name_buf, sizeof(name_buf)) > 0) {
                formats[i].formatName = _strdup(name_buf);
            }
        }
    }

    CLIPRDR_FORMAT_LIST list;
    memset(&list, 0, sizeof(list));
    list.common.msgType = CB_FORMAT_LIST;
    list.numFormats = num_formats;
    list.formats = formats;

    UINT rc = CHANNEL_RC_OK;
    EnterCriticalSection(&clip->req_lock);
    if (!InterlockedCompareExchange(&clip->closing, 0, 0) &&
        clip->context && clip->context->ClientFormatList) {
        rc = clip->context->ClientFormatList(clip->context, &list);
    }
    LeaveCriticalSection(&clip->req_lock);

    for (uint32_t i = 0; i < num_formats; ++i) {
        free(formats[i].formatName);
    }
    free(formats);
    return rc;
}

/* ============================================================================
 * STA Clipboard Message Window Proc (per-HWND GWLP_USERDATA, multi-tab safe)
 * ============================================================================ */

static BOOL dh_is_gdi_handle_format(UINT fmt) {
    return fmt == CF_BITMAP || fmt == CF_METAFILEPICT || fmt == CF_ENHMETAFILE ||
           fmt == CF_PALETTE || fmt == CF_OWNERDISPLAY || fmt == CF_DSPTEXT ||
           fmt == CF_DSPBITMAP || fmt == CF_DSPMETAFILEPICT || fmt == CF_DSPENHMETAFILE ||
           fmt == CF_HDROP;
}

static void dh_publish_remote_formats_on_sta(DhWinCliprdr* clip) {
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return;
    clip->suppress_update = TRUE;
    if (clip->data_obj) {
        if (OleIsCurrentClipboard(clip->data_obj) == S_OK) {
            OleSetClipboard(NULL);
        }
        IDataObject_Release(clip->data_obj);
        clip->data_obj = NULL;
    }
    if (dh_try_open_clipboard(clip->hwnd)) {
        if (EmptyClipboard()) {
            EnterCriticalSection(&clip->lock);
            for (size_t i = 0; i < clip->map_count; ++i) {
                UINT local_id = clip->mappings[i].local_id;
                if (local_id != 0 && !dh_is_gdi_handle_format(local_id)) {
                    SetClipboardData(local_id, NULL);
                }
            }
            LeaveCriticalSection(&clip->lock);
        }
        CloseClipboard();
    }
    clip->suppress_update = FALSE;
}

static LRESULT CALLBACK dh_clip_wnd_proc(HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam) {
    if (msg == WM_NCCREATE) {
        CREATESTRUCTW* cs = (CREATESTRUCTW*)lparam;
        if (cs && cs->lpCreateParams) {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (LONG_PTR)cs->lpCreateParams);
        }
        return TRUE;
    }

    DhWinCliprdr* clip = (DhWinCliprdr*)GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if (!clip) {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    switch (msg) {
        case WM_CREATE:
            clip->hwnd = hwnd;
            AddClipboardFormatListener(hwnd);
            return 0;

        case WM_CLIPBOARDUPDATE:
            if (!clip->suppress_update &&
                InterlockedCompareExchange(&clip->synced, 0, 0) &&
                !InterlockedCompareExchange(&clip->closing, 0, 0)) {
                BOOL owns_win = (GetClipboardOwner() == hwnd);
                BOOL owns_ole = (clip->data_obj != NULL && OleIsCurrentClipboard(clip->data_obj) == S_OK);
                if (!owns_win && !owns_ole) {
                    dh_send_local_format_list(clip);
                }
            }
            return 0;

        case WM_RENDERFORMAT: {
            UINT fmt = (UINT)wparam;
            HGLOBAL hmem = dh_request_remote_format_data(clip, fmt);
            if (hmem) {
                if (!SetClipboardData(fmt, hmem)) {
                    GlobalFree(hmem);
                }
            }
            return 0;
        }

        case WM_RENDERALLFORMATS: {
            /* Persist CF_UNICODETEXT on clipboard if closing while still owning text */
            if (!InterlockedCompareExchange(&clip->closing, 0, 0)) {
                HGLOBAL htxt = dh_request_remote_format_data(clip, CF_UNICODETEXT);
                if (htxt && dh_try_open_clipboard(hwnd)) {
                    if (EmptyClipboard()) {
                        if (!SetClipboardData(CF_UNICODETEXT, htxt)) {
                            GlobalFree(htxt);
                        }
                    } else {
                        GlobalFree(htxt);
                    }
                    CloseClipboard();
                } else if (htxt) {
                    GlobalFree(htxt);
                }
            }
            return 0;
        }

        case WM_DH_CLIP_PUBLISH_FMT:
            dh_publish_remote_formats_on_sta(clip);
            return 0;

        case WM_DH_CLIP_OLE_SET: {
            if (InterlockedCompareExchange(&clip->closing, 0, 0)) return 0;
            clip->suppress_update = TRUE;
            if (clip->data_obj) {
                if (OleIsCurrentClipboard(clip->data_obj) == S_OK) {
                    OleSetClipboard(NULL);
                }
                IDataObject_Release(clip->data_obj);
                clip->data_obj = NULL;
            }
            IDataObject* obj = dh_create_file_data_object(clip);
            if (obj) {
                /* Set data_obj BEFORE OleSetClipboard so re-entrant WM_CLIPBOARDUPDATE sees ownership! */
                clip->data_obj = obj;
                if (OleSetClipboard(obj) != S_OK) {
                    clip->data_obj = NULL;
                    IDataObject_Release(obj);
                }
            }
            clip->suppress_update = FALSE;
            return 0;
        }

        case WM_DH_CLIP_ANNOUNCE:
            if (InterlockedCompareExchange(&clip->synced, 0, 0) &&
                !InterlockedCompareExchange(&clip->closing, 0, 0)) {
                BOOL owns_win = (GetClipboardOwner() == hwnd);
                BOOL owns_ole = (clip->data_obj != NULL && OleIsCurrentClipboard(clip->data_obj) == S_OK);
                if (!owns_win && !owns_ole) {
                    dh_send_local_format_list(clip);
                }
            }
            return 0;

        case WM_DH_CLIP_SHUTDOWN:
            RemoveClipboardFormatListener(hwnd);
            if (clip->data_obj) {
                if (OleIsCurrentClipboard(clip->data_obj) == S_OK) {
                    OleSetClipboard(NULL);
                }
                IDataObject_Release(clip->data_obj);
                clip->data_obj = NULL;
            }
            if (GetClipboardOwner() == hwnd) {
                if (dh_try_open_clipboard(hwnd)) {
                    EmptyClipboard();
                    CloseClipboard();
                }
            }
            DestroyWindow(hwnd);
            return 0;

        case WM_DESTROY:
            PostQuitMessage(0);
            return 0;

        default:
            return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
}

static DWORD WINAPI dh_clip_sta_thread(LPVOID arg) {
    DhWinCliprdr* clip = (DhWinCliprdr*)arg;
    HRESULT hr = OleInitialize(NULL);

    WNDCLASSEXW wc;
    memset(&wc, 0, sizeof(wc));
    wc.cbSize = sizeof(wc);
    wc.lpfnWndProc = dh_clip_wnd_proc;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"DeskHubRdpCliprdrHiddenWnd";
    RegisterClassExW(&wc);

    HWND hwnd = CreateWindowExW(
        0,
        wc.lpszClassName,
        L"DeskHubRdpClip",
        0,
        0, 0, 0, 0,
        HWND_MESSAGE,
        NULL,
        wc.hInstance,
        clip
    );
    clip->hwnd = hwnd;
    SetEvent(clip->ready_event);

    if (hwnd) {
        MSG msg;
        while (GetMessageW(&msg, NULL, 0, 0) > 0) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if (SUCCEEDED(hr)) {
        OleUninitialize();
    }
    return 0;
}

/* ============================================================================
 * FreeRDP 3 CliprdrClientContext Callbacks
 * ============================================================================ */

static UINT dh_cb_server_capabilities(CliprdrClientContext* ctx, const CLIPRDR_CAPABILITIES* caps) {
    if (!ctx || !caps) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip) return CHANNEL_RC_OK;
    for (UINT32 i = 0; i < caps->cCapabilitiesSets; ++i) {
        CLIPRDR_CAPABILITY_SET* set = &caps->capabilitySets[i];
        if (set->capabilitySetType == CB_CAPSTYPE_GENERAL &&
            set->capabilitySetLength >= CB_CAPSTYPE_GENERAL_LEN) {
            CLIPRDR_GENERAL_CAPABILITY_SET* gen = (CLIPRDR_GENERAL_CAPABILITY_SET*)set;
            clip->server_caps = gen->generalFlags;
            break;
        }
    }
    return CHANNEL_RC_OK;
}

static UINT dh_cb_monitor_ready(CliprdrClientContext* ctx, const CLIPRDR_MONITOR_READY* ready) {
    (void)ready;
    if (!ctx) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return CHANNEL_RC_OK;

    CLIPRDR_CAPABILITIES caps;
    CLIPRDR_GENERAL_CAPABILITY_SET gen;
    memset(&caps, 0, sizeof(caps));
    memset(&gen, 0, sizeof(gen));
    caps.common.msgType = CB_CLIP_CAPS;
    gen.capabilitySetType = CB_CAPSTYPE_GENERAL;
    gen.capabilitySetLength = CB_CAPSTYPE_GENERAL_LEN;
    gen.version = CB_CAPS_VERSION_2;
    gen.generalFlags =
        CB_USE_LONG_FORMAT_NAMES |
        CB_STREAM_FILECLIP_ENABLED |
        CB_FILECLIP_NO_FILE_PATHS |
        CB_HUGE_FILE_SUPPORT_ENABLED;
    caps.cCapabilitiesSets = 1;
    caps.capabilitySets = (CLIPRDR_CAPABILITY_SET*)&gen;
    if (ctx->ClientCapabilities) {
        (void)ctx->ClientCapabilities(ctx, &caps);
    }

    InterlockedExchange(&clip->synced, 1);
    if (clip->hwnd) {
        PostMessageW(clip->hwnd, WM_DH_CLIP_ANNOUNCE, 0, 0);
    }
    return CHANNEL_RC_OK;
}

static UINT dh_cb_server_format_list(CliprdrClientContext* ctx, const CLIPRDR_FORMAT_LIST* list) {
    if (!ctx || !list) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return CHANNEL_RC_OK;

    EnterCriticalSection(&clip->lock);
    dh_clear_mappings_locked(clip);
    if (list->numFormats > clip->map_cap) {
        size_t ncap = list->numFormats + 16;
        DhFormatMapping* nm = (DhFormatMapping*)realloc(clip->mappings, ncap * sizeof(DhFormatMapping));
        if (nm) {
            clip->mappings = nm;
            clip->map_cap = ncap;
        }
    }
    for (uint32_t i = 0; i < list->numFormats && clip->map_count < clip->map_cap; ++i) {
        const CLIPRDR_FORMAT* fmt = &list->formats[i];
        DhFormatMapping* m = &clip->mappings[clip->map_count];
        m->remote_id = fmt->formatId;
        m->name = NULL;
        if (fmt->formatName && fmt->formatName[0]) {
            int wlen = MultiByteToWideChar(CP_UTF8, 0, fmt->formatName, -1, NULL, 0);
            if (wlen > 0) {
                WCHAR* wn = (WCHAR*)malloc((size_t)wlen * sizeof(WCHAR));
                if (wn) {
                    MultiByteToWideChar(CP_UTF8, 0, fmt->formatName, -1, wn, wlen);
                    m->name = wn;
                    m->local_id = RegisterClipboardFormatW(wn);
                } else {
                    m->local_id = fmt->formatId;
                }
            } else {
                m->local_id = fmt->formatId;
            }
        } else {
            /* Unnamed private remote format atoms (>= 0xC000) cannot be safely registered locally */
            if (fmt->formatId >= 0xC000u) {
                continue;
            }
            m->local_id = fmt->formatId;
        }
        clip->map_count++;
    }
    LeaveCriticalSection(&clip->lock);

    /* Acknowledge immediately per MS-RDPECLIP so server does not stall */
    CLIPRDR_FORMAT_LIST_RESPONSE resp;
    memset(&resp, 0, sizeof(resp));
    resp.common.msgType = CB_FORMAT_LIST_RESPONSE;
    resp.common.msgFlags = CB_RESPONSE_OK;
    if (ctx->ClientFormatListResponse) {
        (void)ctx->ClientFormatListResponse(ctx, &resp);
    }

    if (clip->hwnd) {
        if (dh_has_remote_file_descriptor(clip)) {
            PostMessageW(clip->hwnd, WM_DH_CLIP_OLE_SET, 0, 0);
        } else {
            PostMessageW(clip->hwnd, WM_DH_CLIP_PUBLISH_FMT, 0, 0);
        }
    }
    return CHANNEL_RC_OK;
}

static UINT dh_cb_server_format_list_response(
    CliprdrClientContext* ctx, const CLIPRDR_FORMAT_LIST_RESPONSE* resp
) {
    (void)ctx; (void)resp;
    return CHANNEL_RC_OK;
}

static UINT dh_cb_server_format_data_request(
    CliprdrClientContext* ctx, const CLIPRDR_FORMAT_DATA_REQUEST* req
) {
    if (!ctx || !req) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return CHANNEL_RC_OK;

    BYTE* data = NULL;
    uint32_t len = 0;

    /* 1. Check explicit Web/manual override buffer first */
    EnterCriticalSection(&clip->lock);
    if (clip->override_buf && clip->override_len > 0) {
        if ((clip->override_kind == 1 && req->requestedFormatId == CF_UNICODETEXT) ||
            (clip->override_kind == 2 && (req->requestedFormatId == CF_DIB || req->requestedFormatId == CF_DIBV5))) {
            data = (BYTE*)malloc(clip->override_len);
            if (data) {
                memcpy(data, clip->override_buf, clip->override_len);
                len = clip->override_len;
            }
        }
    }
    LeaveCriticalSection(&clip->lock);

    /* 2. FileGroupDescriptorW from local CF_HDROP */
    if (!data && req->requestedFormatId == clip->cf_file_desc_w) {
        (void)dh_build_local_file_group_descriptor(clip, &data, &len);
    }

    /* 3. Any native local Windows clipboard format (Text, DIB, PNG, HTML, RTF, etc.) */
    if (!data && dh_try_open_clipboard(NULL)) {
        HANDLE hclip = GetClipboardData(req->requestedFormatId);
        if (hclip) {
            SIZE_T sz = GlobalSize(hclip);
            void* ptr = GlobalLock(hclip);
            if (ptr && sz > 0 && sz <= (SIZE_T)(128u * 1024u * 1024u)) {
                data = (BYTE*)malloc(sz);
                if (data) {
                    memcpy(data, ptr, sz);
                    len = (uint32_t)sz;
                }
            }
            if (ptr) GlobalUnlock(hclip);
        }
        CloseClipboard();
    }

    CLIPRDR_FORMAT_DATA_RESPONSE resp;
    memset(&resp, 0, sizeof(resp));
    resp.common.msgType = CB_FORMAT_DATA_RESPONSE;
    if (data && len > 0) {
        resp.common.msgFlags = CB_RESPONSE_OK;
        resp.common.dataLen = len;
        resp.requestedFormatData = data;
    } else {
        resp.common.msgFlags = CB_RESPONSE_FAIL;
    }
    UINT rc = ctx->ClientFormatDataResponse ? ctx->ClientFormatDataResponse(ctx, &resp) : CHANNEL_RC_OK;
    free(data);
    return rc;
}

static UINT dh_cb_server_format_data_response(
    CliprdrClientContext* ctx, const CLIPRDR_FORMAT_DATA_RESPONSE* resp
) {
    if (!ctx || !resp) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip) return CHANNEL_RC_OK;

    HGLOBAL hmem = NULL;
    BOOL ok = FALSE;
    if ((resp->common.msgFlags & CB_RESPONSE_OK) &&
        resp->requestedFormatData && resp->common.dataLen > 0) {
        hmem = GlobalAlloc(GMEM_MOVEABLE, resp->common.dataLen);
        if (hmem) {
            void* dst = GlobalLock(hmem);
            if (dst) {
                memcpy(dst, resp->requestedFormatData, resp->common.dataLen);
                GlobalUnlock(hmem);
                ok = TRUE;
            } else {
                GlobalFree(hmem);
                hmem = NULL;
            }
        }
    }

    EnterCriticalSection(&clip->lock);
    if (clip->resp_hmem) GlobalFree(clip->resp_hmem);
    clip->resp_hmem = hmem;
    clip->resp_ok = ok;
    LeaveCriticalSection(&clip->lock);
    SetEvent(clip->data_event);
    return CHANNEL_RC_OK;
}

static UINT dh_cb_server_file_contents_request(
    CliprdrClientContext* ctx, const CLIPRDR_FILE_CONTENTS_REQUEST* req
) {
    if (!ctx || !req) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return CHANNEL_RC_OK;

    BYTE* buf = NULL;
    uint32_t out_len = 0;
    BOOL ok = FALSE;

    WCHAR* path_copy = NULL;
    FILEDESCRIPTORW desc_copy;
    memset(&desc_copy, 0, sizeof(desc_copy));
    EnterCriticalSection(&clip->lock);
    if (req->listIndex < clip->local_file_count &&
        clip->local_files[req->listIndex] && clip->local_descs[req->listIndex]) {
        path_copy = _wcsdup(clip->local_files[req->listIndex]);
        desc_copy = *clip->local_descs[req->listIndex];
    }
    LeaveCriticalSection(&clip->lock);

    if (path_copy) {
        if ((req->dwFlags & FILECONTENTS_SIZE) != 0) {
            buf = (BYTE*)calloc(1, 8);
            if (buf) {
                uint64_t fsz = ((uint64_t)desc_copy.nFileSizeHigh << 32) | (uint64_t)desc_copy.nFileSizeLow;
                memcpy(buf, &fsz, 8);
                out_len = 8;
                ok = TRUE;
            }
        } else if ((req->dwFlags & FILECONTENTS_RANGE) != 0 && req->cbRequested > 0 && req->cbRequested <= 16u * 1024u * 1024u) {
            HANDLE hf = CreateFileW(
                path_copy,
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                NULL,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
                NULL
            );
            if (hf != INVALID_HANDLE_VALUE) {
                LARGE_INTEGER pos;
                pos.QuadPart = (LONGLONG)(((uint64_t)req->nPositionHigh << 32) | (uint64_t)req->nPositionLow);
                if (SetFilePointerEx(hf, pos, NULL, FILE_BEGIN)) {
                    buf = (BYTE*)malloc(req->cbRequested);
                    if (buf) {
                        DWORD nread = 0;
                        if (ReadFile(hf, buf, req->cbRequested, &nread, NULL)) {
                            out_len = (uint32_t)nread;
                            ok = TRUE;
                        }
                    }
                }
                CloseHandle(hf);
            }
        }
        free(path_copy);
    }

    CLIPRDR_FILE_CONTENTS_RESPONSE resp;
    memset(&resp, 0, sizeof(resp));
    resp.common.msgType = CB_FILECONTENTS_RESPONSE;
    resp.streamId = req->streamId;
    if (ok) {
        resp.common.msgFlags = CB_RESPONSE_OK;
        resp.cbRequested = out_len;
        resp.requestedData = buf;
    } else {
        resp.common.msgFlags = CB_RESPONSE_FAIL;
        resp.cbRequested = 0;
        resp.requestedData = NULL;
    }
    UINT rc = ctx->ClientFileContentsResponse ? ctx->ClientFileContentsResponse(ctx, &resp) : CHANNEL_RC_OK;
    free(buf);
    return rc;
}

static UINT dh_cb_server_file_contents_response(
    CliprdrClientContext* ctx, const CLIPRDR_FILE_CONTENTS_RESPONSE* resp
) {
    if (!ctx || !resp) return CHANNEL_RC_OK;
    DhWinCliprdr* clip = (DhWinCliprdr*)ctx->custom;
    if (!clip) return CHANNEL_RC_OK;

    BYTE* copy = NULL;
    uint32_t sz = 0;
    BOOL ok = FALSE;
    if (resp->common.msgFlags & CB_RESPONSE_OK) {
        sz = resp->cbRequested;
        if (sz == 0) {
            ok = TRUE;
        } else if (resp->requestedData) {
            copy = (BYTE*)malloc(sz);
            if (copy) {
                memcpy(copy, resp->requestedData, sz);
                ok = TRUE;
            }
        }
    }

    EnterCriticalSection(&clip->lock);
    free(clip->resp_fdata);
    clip->resp_fdata = copy;
    clip->resp_fsize = sz;
    clip->resp_fok = ok;
    LeaveCriticalSection(&clip->lock);
    SetEvent(clip->file_event);
    return CHANNEL_RC_OK;
}

/* ============================================================================
 * Public Lifecycle & Push API
 * ============================================================================ */

DhWinCliprdr* dh_winclip_create(CliprdrClientContext* cliprdr) {
    if (!cliprdr) return NULL;
    DhWinCliprdr* clip = (DhWinCliprdr*)calloc(1, sizeof(DhWinCliprdr));
    if (!clip) return NULL;

    clip->context = cliprdr;
    clip->cf_file_desc_w = RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW);
    clip->cf_file_contents = RegisterClipboardFormatW(CFSTR_FILECONTENTS);
    InitializeCriticalSection(&clip->lock);
    InitializeCriticalSection(&clip->req_lock);

    clip->ready_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    clip->shutdown_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    clip->data_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    clip->file_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!clip->ready_event || !clip->shutdown_event || !clip->data_event || !clip->file_event) {
        dh_winclip_destroy(clip);
        return NULL;
    }

    clip->thread = CreateThread(NULL, 0, dh_clip_sta_thread, clip, 0, NULL);
    if (!clip->thread) {
        dh_winclip_destroy(clip);
        return NULL;
    }
    WaitForSingleObject(clip->ready_event, 3000);

    cliprdr->custom = clip;
    cliprdr->ServerCapabilities = dh_cb_server_capabilities;
    cliprdr->MonitorReady = dh_cb_monitor_ready;
    cliprdr->ServerFormatList = dh_cb_server_format_list;
    cliprdr->ServerFormatListResponse = dh_cb_server_format_list_response;
    cliprdr->ServerFormatDataRequest = dh_cb_server_format_data_request;
    cliprdr->ServerFormatDataResponse = dh_cb_server_format_data_response;
    cliprdr->ServerFileContentsRequest = dh_cb_server_file_contents_request;
    cliprdr->ServerFileContentsResponse = dh_cb_server_file_contents_response;
    return clip;
}

void dh_winclip_destroy(DhWinCliprdr* clip) {
    if (!clip) return;
    InterlockedExchange(&clip->closing, 1);
    if (clip->shutdown_event) SetEvent(clip->shutdown_event);
    if (clip->data_event) SetEvent(clip->data_event);
    if (clip->file_event) SetEvent(clip->file_event);

    if (clip->context) {
        clip->context->custom = NULL;
        clip->context->ServerCapabilities = NULL;
        clip->context->MonitorReady = NULL;
        clip->context->ServerFormatList = NULL;
        clip->context->ServerFormatListResponse = NULL;
        clip->context->ServerFormatDataRequest = NULL;
        clip->context->ServerFormatDataResponse = NULL;
        clip->context->ServerFileContentsRequest = NULL;
        clip->context->ServerFileContentsResponse = NULL;
    }

    if (clip->hwnd) {
        PostMessageW(clip->hwnd, WM_DH_CLIP_SHUTDOWN, 0, 0);
    }
    if (clip->thread) {
        WaitForSingleObject(clip->thread, 3000);
        CloseHandle(clip->thread);
        clip->thread = NULL;
    }

    EnterCriticalSection(&clip->req_lock);
    clip->context = NULL;
    LeaveCriticalSection(&clip->req_lock);

    EnterCriticalSection(&clip->lock);
    dh_clear_mappings_locked(clip);
    free(clip->mappings);
    clip->mappings = NULL;
    dh_clear_local_files_locked(clip);
    if (clip->resp_hmem) {
        GlobalFree(clip->resp_hmem);
        clip->resp_hmem = NULL;
    }
    free(clip->resp_fdata);
    clip->resp_fdata = NULL;
    free(clip->override_buf);
    clip->override_buf = NULL;
    LeaveCriticalSection(&clip->lock);

    if (clip->ready_event) CloseHandle(clip->ready_event);
    if (clip->shutdown_event) CloseHandle(clip->shutdown_event);
    if (clip->data_event) CloseHandle(clip->data_event);
    if (clip->file_event) CloseHandle(clip->file_event);
    DeleteCriticalSection(&clip->req_lock);
    DeleteCriticalSection(&clip->lock);
    free(clip);
}

void dh_winclip_announce_local(DhWinCliprdr* clip) {
    if (!clip || InterlockedCompareExchange(&clip->closing, 0, 0)) return;
    if (clip->hwnd) {
        PostMessageW(clip->hwnd, WM_DH_CLIP_ANNOUNCE, 0, 0);
    }
}

int32_t dh_winclip_push_text(DhWinCliprdr* clip, const char* utf8_text, size_t len) {
    if (!clip || !utf8_text || InterlockedCompareExchange(&clip->closing, 0, 0)) return -1;
    if (!clip->context || !clip->context->ClientFormatList) return -1;
    int wlen = MultiByteToWideChar(CP_UTF8, 0, utf8_text, (int)len, NULL, 0);
    if (wlen <= 0) return -2;
    uint32_t byte_len = (uint32_t)((wlen + 1) * sizeof(WCHAR));
    uint8_t* wbuf = (uint8_t*)calloc(1, byte_len);
    if (!wbuf) return -3;
    MultiByteToWideChar(CP_UTF8, 0, utf8_text, (int)len, (WCHAR*)wbuf, wlen);

    EnterCriticalSection(&clip->lock);
    free(clip->override_buf);
    clip->override_buf = wbuf;
    clip->override_len = byte_len;
    clip->override_kind = 1;
    LeaveCriticalSection(&clip->lock);

    CLIPRDR_FORMAT fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.formatId = CF_UNICODETEXT;
    CLIPRDR_FORMAT_LIST list;
    memset(&list, 0, sizeof(list));
    list.common.msgType = CB_FORMAT_LIST;
    list.numFormats = 1;
    list.formats = &fmt;
    int32_t res = -4;
    EnterCriticalSection(&clip->req_lock);
    if (!InterlockedCompareExchange(&clip->closing, 0, 0) &&
        clip->context && clip->context->ClientFormatList) {
        res = (clip->context->ClientFormatList(clip->context, &list) == CHANNEL_RC_OK) ? 0 : -4;
    }
    LeaveCriticalSection(&clip->req_lock);
    return res;
}

int32_t dh_winclip_push_dib(DhWinCliprdr* clip, const uint8_t* dib_data, size_t len) {
    if (!clip || !dib_data || len < 40 || len > 64u * 1024u * 1024u ||
        InterlockedCompareExchange(&clip->closing, 0, 0)) {
        return -1;
    }
    uint8_t* dbuf = (uint8_t*)malloc(len);
    if (!dbuf) return -3;
    memcpy(dbuf, dib_data, len);

    EnterCriticalSection(&clip->lock);
    free(clip->override_buf);
    clip->override_buf = dbuf;
    clip->override_len = (uint32_t)len;
    clip->override_kind = 2;
    LeaveCriticalSection(&clip->lock);

    CLIPRDR_FORMAT fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.formatId = CF_DIB;
    CLIPRDR_FORMAT_LIST list;
    memset(&list, 0, sizeof(list));
    list.common.msgType = CB_FORMAT_LIST;
    list.numFormats = 1;
    list.formats = &fmt;
    int32_t res = -4;
    EnterCriticalSection(&clip->req_lock);
    if (!InterlockedCompareExchange(&clip->closing, 0, 0) &&
        clip->context && clip->context->ClientFormatList) {
        res = (clip->context->ClientFormatList(clip->context, &list) == CHANNEL_RC_OK) ? 0 : -4;
    }
    LeaveCriticalSection(&clip->req_lock);
    return res;
}

#endif /* _WIN32 */
