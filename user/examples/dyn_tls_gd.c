/*
 * Global-dynamic TLS program for the guest `ld` test.
 *
 * The host gcc cannot link an OCTAGRAM executable, but it can compile this
 * file with -ftls-model=global-dynamic. Because `dyn_tls_lib_value` is
 * defined in another object, gcc emits R_X86_64_TLSGD (with the `- 4` addend
 * it always uses) plus a call to __tls_get_addr, so the guest has to link
 * these objects with the native ld, which fills the two-word descriptor, and
 * run the result to prove the runtime half as well.
 *
 * This object supplies its own `_start` instead of using crt0.o: crt0 also
 * needs the linker-script symbols __init_array_start/__fini_array_start, which
 * the native ld does not synthesise yet, and they have nothing to do with TLS.
 */
#include <stdio.h>

extern __thread volatile unsigned long dyn_tls_lib_value;
extern int __oct_tls_initialize(void);

__asm__(
    ".section .text.start,\"ax\",@progbits\n"
    ".globl _start\n"
    ".type _start,@function\n"
    "_start:\n"
    "    and $-16, %rsp\n"
    "    call __oct_tls_initialize\n"
    "    test %eax, %eax\n"
    "    jnz 1f\n"
    "    call main\n"
    "    mov %eax, %edi\n"
    "    xor %eax, %eax\n"
    "    int $0x80\n"
    "1:\n"
    "    mov $127, %edi\n"
    "    xor %eax, %eax\n"
    "    int $0x80\n"
    "    hlt\n"
);

int main(void)
{
    if (dyn_tls_lib_value != 41) {
        return 1;
    }
    dyn_tls_lib_value += 1;
    if (dyn_tls_lib_value != 42) {
        return 2;
    }

    puts("dynamic TLS initialized");
    return 0;
}
