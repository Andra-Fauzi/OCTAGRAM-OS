#ifndef OCTAGRAM_SYS_TIME_H
#define OCTAGRAM_SYS_TIME_H

#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif


struct timeval {
    time_t tv_sec;
    suseconds_t tv_usec;
};

int gettimeofday(struct timeval *time_value, void *timezone);

/* POSIX utimes: kept next to gettimeofday because posix_compat.h for
 * <filesystem> includes this header. OCTAGRAM has no timestamp syscall, so it
 * reports ENOSYS rather than pretending the update happened. */
struct timeval;
int utimes(const char *path, const struct timeval times[2]);

/* glibc's <sys/time.h> also publishes the select() family: portable C code
 * (OpenSSL's apps, libssh2, ...) calls select() after including only this
 * header. The include stays at the end so struct timeval is already defined
 * when <sys/select.h> declares select(). */
#include <sys/select.h>


#ifdef __cplusplus
}
#endif

#endif
