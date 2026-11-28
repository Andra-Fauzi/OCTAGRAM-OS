#ifndef OCTAGRAM_SYS_IPC_H
#define OCTAGRAM_SYS_IPC_H

/* POSIX SysV IPC identifiers. OCTAGRAM has no SysV IPC objects, so the calls
 * these constants belong to report ENOSYS; the definitions exist because
 * <sys/shm.h> consumers (OpenSSL's rand seeding, glib) name them. */

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef int key_t;

#define IPC_PRIVATE ((key_t)0)
#define IPC_CREAT 01000
#define IPC_EXCL 02000
#define IPC_NOWAIT 04000

#define IPC_RMID 0
#define IPC_SET 1
#define IPC_STAT 2
#define IPC_INFO 3

struct ipc_perm {
    key_t ipc_key;
    unsigned short ipc_mode;
};

#ifdef __cplusplus
}
#endif

#endif
