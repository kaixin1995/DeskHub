#ifndef DESKHUB_WIN_CLIPRDR_H
#define DESKHUB_WIN_CLIPRDR_H

#ifdef _WIN32

#include <stdint.h>
#include <stddef.h>
#include <freerdp/client/cliprdr.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct DhWinCliprdr DhWinCliprdr;

/* Initialize and attach native Windows clipboard engine (Text + Image + HTML/RTF + Files/Folders)
 * onto a connected FreeRDP 3 CliprdrClientContext. Multi-tab & disconnect safe. */
DhWinCliprdr* dh_winclip_create(CliprdrClientContext* cliprdr);

/* Signal shutdown, release OLE/clipboard ownership cleanly, join STA thread, and free memory. */
void dh_winclip_destroy(DhWinCliprdr* clip);

/* Explicitly announce current local OS clipboard to the remote RDP server
 * (no-op if the remote session itself currently owns the local clipboard). */
void dh_winclip_announce_local(DhWinCliprdr* clip);

/* Push an explicit UTF-8 text payload into the remote RDP clipboard (used by Web Workbench / manual push). */
int32_t dh_winclip_push_text(DhWinCliprdr* clip, const char* utf8_text, size_t len);

/* Push an explicit CF_DIB image payload into the remote RDP clipboard. */
int32_t dh_winclip_push_dib(DhWinCliprdr* clip, const uint8_t* dib_data, size_t len);

#ifdef __cplusplus
}
#endif

#endif /* _WIN32 */
#endif /* DESKHUB_WIN_CLIPRDR_H */
