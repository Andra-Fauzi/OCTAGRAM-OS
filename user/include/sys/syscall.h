#ifndef OCTAGRAM_SYS_SYSCALL_H
#define OCTAGRAM_SYS_SYSCALL_H

#define SYS_gettid 186
/* LLVM's Unix/Threading.inc reports the current thread id as
 * `syscall(__NR_gettid)`, the spelling <asm/unistd.h> provides on glibc.
 * OCTAGRAM only ships the SYS_* names, so alias the raw number here. */
#ifndef __NR_gettid
#define __NR_gettid SYS_gettid
#endif
#define SYS_set_tid_address 218
#define SYS_rt_sigaction 13
#define SYS_rt_sigprocmask 14
#define SYS_mmap 9
#define SYS_munmap 11
#define SYS_futex 202
/* Used by LLVM's Unix/Signals.inc to re-raise a fatal signal with its
 * original siginfo. The kernel has no implementation yet, so the call reports
 * ENOSYS and the signal is simply not re-raised; it is on the crash-reporting
 * path, not the normal execution path. */
#define SYS_rt_tgsigqueueinfo 297

#ifdef __cplusplus
extern "C" {
#endif

long syscall(long number, ...);

#ifdef __cplusplus
}
#endif

#endif
