PHDRS {
    image PT_LOAD FILEHDR PHDRS FLAGS(5);
    dynamic PT_DYNAMIC FLAGS(4);
}
SECTIONS {
    . = SIZEOF_HEADERS;
    .hash : { *(.hash) } :image
    .gnu.hash : { *(.gnu.hash) } :image
    .dynsym : { *(.dynsym) } :image
    .dynstr : { *(.dynstr) } :image
    .gnu.version : { *(.gnu.version) } :image
    .gnu.version_d : { *(.gnu.version_d) } :image
    .dynamic : { *(.dynamic) } :image :dynamic
    .text : { *(.text*) } :image
    HIDDEN(vvar = -4096);
    ASSERT(. <= 4096, "vDSO exceeds one page")
    /DISCARD/ : { *(.comment) *(.note*) *(.eh_frame*) }
}
