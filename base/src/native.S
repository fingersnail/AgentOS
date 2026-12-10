# SysV args: RX entry, writable frame, view table, yield byte, landing RSP.
.section .text.native,"ax",@progbits
.global base_enter_native
base_enter_native:
    push %r12
    push %r13
    push %r14
    push %r15
    sub $24, %rsp                 # aligned before the call
    stmxcsr (%rsp)
    movl $0x1f80, 4(%rsp)
    ldmxcsr 4(%rsp)
    mov %rsp, (%r8)
    mov %rdi, %rax
    mov %rsi, %rdi
    mov %rdx, %rsi
    mov %rcx, %rdx
    # Establish the ABI also for hardware faults in an entry prologue.
    mov 0(%rdi), %r8
    mov 8(%rdi), %r9
    mov 16(%rdi), %r10
    mov 24(%rdi), %r11
    mov 32(%rdi), %r12
    mov 40(%rdi), %r13
    mov 48(%rdi), %r14
    mov 56(%rdi), %r15
    movdqu 64(%rdi), %xmm0
    movdqu 80(%rdi), %xmm1
    movdqu 96(%rdi), %xmm2
    movdqu 112(%rdi), %xmm3
    movdqu 128(%rdi), %xmm4
    movdqu 144(%rdi), %xmm5
    movdqu 160(%rdi), %xmm6
    movdqu 176(%rdi), %xmm7
    call *%rax
.global base_native_landing
base_native_landing:
    ldmxcsr (%rsp)
    add $24, %rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    ret
