# Multiboot v1 enters protected mode with paging off, EAX magic and EBX MBI.
.section .multiboot,"a",@progbits
.balign 4
.long 0x1badb002, 3, -(0x1badb002 + 3)

.section .text.boot,"ax",@progbits
.code32
.global _start
_start:
    cli
    cld
    movl %eax, %esi
    movl %ebx, %edi
    movl $boot_stack_top, %esp
    # Bootstrap identity map of the low GiB; Rust replaces it with 4 KiB PTEs.
    movl $boot_pdpt, %eax
    orl $3, %eax
    movl %eax, boot_pml4
    movl $boot_pd, %eax
    orl $3, %eax
    movl %eax, boot_pdpt
    xorl %ecx, %ecx
1:  movl %ecx, %eax
    shll $21, %eax
    orl $0x83, %eax
    movl %eax, boot_pd(,%ecx,8)
    incl %ecx
    cmpl $512, %ecx
    jne 1b
    movl $boot_pml4, %eax
    movl %eax, %cr3
    movl %cr4, %eax
    orl $0x620, %eax                 # PAE, OSFXSR, OSXMMEXCPT
    movl %eax, %cr4
    movl $0xc0000080, %ecx
    rdmsr
    orl $0x900, %eax                 # long mode + NX
    wrmsr
    movl %cr0, %eax
    andl $~12, %eax                  # clear EM and TS
    orl $0x80010003, %eax            # paging, WP, MP, PE
    movl %eax, %cr0
    lgdt gdt_ptr
    ljmp $8, $long_entry
.code64
long_entry:
    movw $16, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    xor %eax, %eax
    movw %ax, %fs
    movw %ax, %gs
    fninit
    movq $boot_stack_top, %rsp
    xorl %ebp, %ebp
    xchgl %edi, %esi                 # SysV: magic, MBI
    call base_multiboot
    ud2

.section .rodata.boot,"a",@progbits
.balign 8
gdt:
    .quad 0, 0x00af9a000000ffff, 0x00cf92000000ffff, 0x00cf9a000000ffff
gdt_ptr:
    .word 31
    .long gdt

.section .bss.boot,"aw",@nobits
.balign 4096
boot_pml4: .skip 4096
boot_pdpt: .skip 4096
boot_pd:   .skip 4096
.balign 4096
.global boot_stack_guard
boot_stack_guard: .skip 4096
# The BSP also runs the outer scenario dispatcher. A debug Linux shell
# reaches more than 86 KiB on this stack before returning to the dispatcher.
.global boot_stack_bottom
boot_stack_bottom: .skip 131072
.global boot_stack_top
boot_stack_top:

# SIPI starts in 16-bit real mode at CS=0x800, IP=0. Only this stub is
# copied to reserved low RAM. Its protected-mode continuation lives in .text.
.section .rodata.apboot,"a",@progbits
.code16
.global ap_stub, ap_stub_end
ap_stub:
    cli
    cld
    lgdtl %cs:(ap_descriptor-ap_stub)
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $24, $ap_protected
ap_descriptor:
    .word 31
    .long gdt
ap_stub_end:

.section .text.boot,"ax",@progbits
.code32
ap_protected:
    movw $16,%ax
    movw %ax,%ds
    movw %ax,%es
    movw %ax,%ss
    movl ap_root,%eax
    movl %eax,%cr3
    movl %cr4,%eax
    orl $0x620,%eax
    movl %eax,%cr4
    movl $0xc0000080,%ecx
    rdmsr
    orl $0x900,%eax
    wrmsr
    movl %cr0,%eax
    andl $~12,%eax
    orl $0x80010003,%eax
    movl %eax,%cr0
    ljmp $8,$ap_long
.code64
ap_long:
    fninit
    movq ap_stack(%rip),%rsp
    xor %ebp,%ebp
    call base_ap
    ud2

# Called after ExitBootServices using the firmware identity map. Keep RDI
# (handoff pointer) across the far return into the kernel's GDT.
.section .text.boot,"ax",@progbits
.code64
.global uefi_entry
uefi_entry:
    cli
    cld
    movq $boot_stack_top, %rsp
    lgdt gdt_ptr64(%rip)
    pushq $8
    leaq 1f(%rip), %rax
    pushq %rax
    lretq
1:  movw $16, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    xorl %eax, %eax
    movw %ax, %fs
    movw %ax, %gs
    movq %cr4, %rax
    orq $0x620, %rax
    movq %rax, %cr4
    movl $0xc0000080, %ecx
    rdmsr
    orl $0x800, %eax
    wrmsr
    movq %cr0, %rax
    andq $~12, %rax
    orq $0x10002, %rax
    movq %rax, %cr0
    fninit
    xorl %ebp, %ebp
    call base_efi
    ud2

.section .rodata.boot,"a",@progbits
gdt_ptr64:
    .word 31
    .quad gdt

.section .note.wagent,"a",@note
.balign 4
.long 7, 8, 1
.asciz "wAgent"
.balign 4
.quad uefi_entry
