#ifndef OCTAGRAM_SYS_SHM_H
#define OCTAGRAM_SYS_SHM_H

/* POSIX SysV shared memory. The OCTAGRAM kernel has no SysV IPC, so shmget()
 * fails with ENOSYS and callers fall back; the header exists because portable
 * code (OpenSSL's rand seeding) includes it on Unix targets. */

#include <stddef.h>
#include <sys/ipc.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SHM_RDONLY 010000
#define SHM_RND 020000
#define SHM_FAILED ((void *)-1)

struct shmid_ds {
    struct ipc_perm shm_perm;
    size_t shm_segsz;
};

int shmget(key_t key, size_t size, int flags);
void *shmat(int shmid, const void *address, int flags);
int shmdt(const void *address);
int shmctl(int shmid, int command, struct shmid_ds *buffer);

#ifdef __cplusplus
}
#endif

#endif
