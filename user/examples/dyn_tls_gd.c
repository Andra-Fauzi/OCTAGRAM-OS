/*
 * Global-dynamic TLS program for the guest `ld` test.
 *
 * The host gcc cannot link an OCTAGRAM executable, but it can compile this
 * file with -ftls-model=global-dynamic. Because `dyn_tls_lib_value` is
 * defined in another object, gcc emits R_X86_64_TLSGD (with the `- 4` addend
 * it always uses) plus a call to __tls_get_addr, so the guest has to link
 * these objects with the native ld, which fills the two-word descriptor, and
 * run the result to prove the runtime half as well. The guest links crt0.o too:
 * the native ld now synthesises the __init_array_* symbols it needs.
 */
#include <stdio.h>

extern __thread volatile unsigned long dyn_tls_lib_value;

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
