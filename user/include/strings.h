#ifndef OCTAGRAM_STRINGS_H
#define OCTAGRAM_STRINGS_H

/* POSIX <strings.h>: the case-insensitive comparisons live here, not in
 * <string.h>. OpenSSL's internal e_os.h includes this header unconditionally on
 * Unix targets, and so do libssh2 and curl, so the file has to exist even
 * though OCTAGRAM implements the functions in runtime.c next to strncmp. */

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

int strcasecmp(const char *left, const char *right);
int strncasecmp(const char *left, const char *right, size_t count);

#ifdef __cplusplus
}
#endif

#endif
