# Private, position-independent fixtures for the hardware return paths. No
# assembler symbol is exported as a general bytes-to-function capability.
.section .rodata.native_samples,"a",@progbits
.global sample_exit, sample_div, sample_ud, sample_pf, sample_checkpoint, sample_end
sample_exit:
    # The caller pins one eight-byte view.
    mov (%rsi), %rax
    add (%rax), %r8
    mov %r8, (%rdi)
    mov $7, %eax
    ret
sample_div:
    inc %r8
    inc %r15
    pxor %xmm7, %xmm7
    pxor %xmm2, %xmm2
    xor %eax, %eax
    xor %edx, %edx
    xor %ecx, %ecx
    div %ecx
    ret
sample_ud:
    ud2
sample_pf:
    # Attempt to write this very instruction to verify the live RX permission.
    movb $0, sample_pf(%rip)
    ret
sample_checkpoint:
    cmpb $0, (%rdx)
    je sample_checkpoint
    movabs $0x400000001, %rax
    ret
sample_end:
