ENTRY(_start)
SECTIONS {
  . = 0x200000;
  __kernel_start = .;
  .multiboot : { KEEP(*(.multiboot)) }
  .note.wagent : { KEEP(*(.note.wagent)) }
  . = ALIGN(0x1000);
  __text_start = .;
  .text : { KEEP(*(.text.boot)) *(.text .text.*) }
  . = ALIGN(0x1000);
  __rodata_start = .;
  .rodata : { *(.rodata .rodata.*) . = ALIGN(8);
    __irq_locks_start = .; KEEP(*(base_irq_locks)) __irq_locks_end = .;
    *(.eh_frame_hdr) *(.eh_frame) }
  . = ALIGN(0x1000);
  __data_start = .;
  .data : { *(.data .data.*) }
  .got : { *(.got .got.*) }
  .bss (NOLOAD) : { *(.bss .bss.*) *(COMMON) }
  . = ALIGN(0x1000);
  __kernel_end = .;
  /DISCARD/ : { *(.comment) *(.note*) }
}
