#ifndef OCTAGRAM_NETINET_TCP_H
#define OCTAGRAM_NETINET_TCP_H

/* TCP socket options. The shared constants live in <netinet/in.h>; this header
 * exists because portable code (OpenSSL, curl, libssh2) includes
 * <netinet/tcp.h> for setsockopt(TCP_NODELAY, ...) on Unix targets. */

#include <netinet/in.h>

#ifndef TCP_NODELAY
#define TCP_NODELAY 1
#endif
#define TCP_MAXSEG 2
#define TCP_KEEPIDLE 4
#define TCP_KEEPINTVL 5
#define TCP_KEEPCNT 6
#define TCP_SYNCNT 7
#define TCP_USER_TIMEOUT 18

#endif
