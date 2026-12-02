OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

PHDRS
{
    /* FILEHDR/PHDRS place the ELF header and program headers inside the
       first loadable segment. The loader reports the headers' runtime address
       as AT_PHDR, and dladdr needs it to describe a static program; without
       the keywords the headers belong to no segment, AT_PHDR is 0, and a
       static rustc cannot derive its default sysroot. LLD allocates the
       headers into a PT_LOAD only when the script names them this way. */
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
    tls PT_TLS FLAGS(4);
}

SECTIONS
{
    . = 0x400000;
    .text : ALIGN(16) {
        *(.text.start)
        *(.text .text.*)
        *(.rodata .rodata.*)
    } :text

    . = ALIGN(0x1000);
    /* Place GOT sections before TLS. Otherwise LLD may insert an orphan
       .got between .tdata and .tbss, splitting the PT_TLS image. */
    .got : {
        *(.got .got.*)
        *(.igot .igot.*)
        *(.got.plt)
        *(.igot.plt)
    } :data

    .tdata : ALIGN(16) {
        __oct_tls_start = .;
        *(.tdata .tdata.*)
    } :tls :data

    .tbss : ALIGN(16) {
        *(.tbss .tbss.*)
        __oct_tls_end = .;
    } :data :tls

    . = __oct_tls_end;
    .data : {
        *(.data .data.*)
        . = ALIGN(8);
        __oct_tls_filesz = .;
        QUAD(SIZEOF(.tdata))
        __oct_tls_size = .;
        QUAD(__oct_tls_end - __oct_tls_start)
        __oct_tls_align = .;
        QUAD(MAX(ALIGNOF(.tdata), ALIGNOF(.tbss)))
    } :data

    /* C++ static constructors and destructors. They live in the writable
       segment because crt0 rewrites nothing but the program may; the entries
       are function pointers collected by the compiler. */
    .init_array : ALIGN(8) {
        __init_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        __init_array_end = .;
    } :data

    .fini_array : ALIGN(8) {
        __fini_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*)))
        KEEP(*(.fini_array))
        __fini_array_end = .;
    } :data

    .bss : {
        *(COMMON)
        *(.bss .bss.*)
    } :data

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}
