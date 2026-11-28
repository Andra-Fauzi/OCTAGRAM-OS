#ifndef OCTAGRAM_NETDB_H
#define OCTAGRAM_NETDB_H

#include <stddef.h>
#include <netinet/in.h>
#include <sys/socket.h>

#ifdef __cplusplus
extern "C" {
#endif

struct hostent {
    char *h_name;
    char **h_aliases;
    int h_addrtype;
    int h_length;
    char **h_addr_list;
};

struct servent {
    char *s_name;
    char **s_aliases;
    int s_port;
    char *s_proto;
};

struct protoent {
    char *p_name;
    char **p_aliases;
    int p_proto;
};

struct addrinfo {
    int ai_flags;
    int ai_family;
    int ai_socktype;
    int ai_protocol;
    socklen_t ai_addrlen;
    struct sockaddr *ai_addr;
    char *ai_canonname;
    struct addrinfo *ai_next;
};

#define AI_PASSIVE 1
#define AI_CANONNAME 2
#define AI_NUMERICHOST 4
#define AI_NUMERICSERV 8

/* Longest numeric host/service strings, as in glibc. OpenSSL's bio_addr.c
 * sizes its buffers with them. */
#define NI_MAXHOST 1025
#define NI_MAXSERV 32

#define NI_NUMERICHOST 1
#define NI_NUMERICSERV 2
#define EAI_FAMILY -1
#define EAI_MEMORY -2
#define EAI_NONAME -3
#define EAI_BADFLAGS -4
#define EAI_SERVICE -5
#define EAI_SOCKTYPE -6
#define EAI_OVERFLOW -7
#define EAI_FAIL -8
#define EAI_SYSTEM -11

#define HOST_NOT_FOUND 1
#define TRY_AGAIN 2
#define NO_RECOVERY 3
#define NO_DATA 4
#define NO_ADDRESS NO_DATA

#ifdef OCTAGRAM_TLS_ERRNO
extern __thread int h_errno;
#elif defined(OCTAGRAM_RUNTIME_ERRNO_ACCESSOR)
int *__h_errno_location(void);
#define h_errno (*__h_errno_location())
#else
extern int h_errno;
#endif

int getaddrinfo(const char *node, const char *service,
                const struct addrinfo *hints, struct addrinfo **result);
void freeaddrinfo(struct addrinfo *result);
const char *gai_strerror(int error);
int getnameinfo(const struct sockaddr *address, socklen_t address_length,
                char *host, socklen_t host_length,
                char *service, socklen_t service_length, int flags);
struct hostent *gethostbyname(const char *name);
struct hostent *gethostbyaddr(const void *address, socklen_t length, int family);

/* OCTAGRAM has no /etc/services or /etc/protocols, so the enumerators report
 * the end of the database (NULL). The declarations exist because portable code
 * links against them. */
struct servent *getservbyname(const char *name, const char *protocol);
struct servent *getservbyport(int port, const char *protocol);
struct servent *getservent(void);
void setservent(int stay_open);
void endservent(void);
struct protoent *getprotobyname(const char *name);
struct protoent *getprotobynumber(int protocol);
struct protoent *getprotoent(void);
void setprotoent(int stay_open);
void endprotoent(void);


#ifdef __cplusplus
}
#endif
#endif
