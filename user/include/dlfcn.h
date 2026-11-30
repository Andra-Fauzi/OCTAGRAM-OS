#ifndef OCTAGRAM_DLFCN_H
#define OCTAGRAM_DLFCN_H

#ifdef __cplusplus
extern "C" {
#endif

#define RTLD_LAZY 0x0001
#define RTLD_NOW 0x0002
#define RTLD_LOCAL 0
#define RTLD_GLOBAL 0x0100

/* Handle semu: "semua objek yang dimuat" dan "objek setelah pemanggil". */
#define RTLD_DEFAULT ((void *)0)
#define RTLD_NEXT ((void *)-1)

/* Filled in by dladdr. `dli_fname` points at the loader's own copy of the
 * object name, so it stays valid as long as the object is loaded. */
typedef struct {
    const char *dli_fname;
    void *dli_fbase;
    const char *dli_sname;
    void *dli_saddr;
} Dl_info;

void *dlopen(const char *path, int flags);
void *dlsym(void *handle, const char *symbol);
int dlclose(void *handle);
char *dlerror(void);

/* Returns non-zero when `address` falls inside a loaded object. A dynamically
 * linked program resolves names through the loader, which owns the symbol
 * tables; a static program describes its own executable image, filling
 * `dli_fname` from argv[0] and `dli_fbase` from the kernel auxiliary vector.
 * Symbol names (`dli_sname`/`dli_saddr`) are only available for dynamically
 * linked programs. Addresses outside every loaded object return 0 with
 * `Dl_info` cleared, as glibc does. */
int dladdr(const void *address, Dl_info *info);


#ifdef __cplusplus
}
#endif
#endif
