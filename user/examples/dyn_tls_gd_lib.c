/*
 * Definition half of the global-dynamic TLS test.
 *
 * The variable is extern to `dyn_tls_gd.c`, so that translation unit uses the
 * global-dynamic model (R_X86_64_TLSGD) instead of the local-dynamic
 * TLSLD/DTPOFF32 pair gcc picks for a file-local __thread variable.
 */
__thread volatile unsigned long dyn_tls_lib_value = 41;
