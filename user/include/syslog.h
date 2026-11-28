#ifndef OCTAGRAM_SYSLOG_H
#define OCTAGRAM_SYSLOG_H

/* POSIX <syslog.h>. OCTAGRAM has no syslog daemon: runtime.c sends the message
 * to the guest's stderr so portable code (OpenSSL's http_server, curl) links
 * and still leaves a trace. */

#include <stdarg.h>

#ifdef __cplusplus
extern "C" {
#endif

#define LOG_EMERG 0
#define LOG_ALERT 1
#define LOG_CRIT 2
#define LOG_ERR 3
#define LOG_WARNING 4
#define LOG_NOTICE 5
#define LOG_INFO 6
#define LOG_DEBUG 7

#define LOG_PID 0x01
#define LOG_CONS 0x02
#define LOG_NDELAY 0x08
#define LOG_NOWAIT 0x10
#define LOG_PERROR 0x20

#define LOG_USER (1 << 3)
#define LOG_DAEMON (3 << 3)
#define LOG_LOCAL0 (16 << 3)

void openlog(const char *ident, int option, int facility);
void closelog(void);
int setlogmask(int mask);
void syslog(int priority, const char *format, ...);

#ifdef __cplusplus
}
#endif

#endif
