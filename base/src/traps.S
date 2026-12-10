# Each entry normalizes the hardware frame to vector, error, RIP, CS,
# RFLAGS, RSP, SS. Interrupts keep live FP state until a different carrier is selected.
.section .text.traps,"ax",@progbits
.altmacro
.macro base_trap_vector n
trap_\n:
    .if !(\n == 8 || \n == 10 || \n == 11 || \n == 12 || \n == 13 || \n == 14 || \n == 17 || \n == 21 || \n == 29 || \n == 30)
    pushq $0
    .endif
    pushq $\n
    jmp trap_common
.endm
.set v, 0
.rept 256
    base_trap_vector %v
    .set v, v+1
.endr

.global trap_common
trap_common:
    cld
    push %rax
    push %rbx
    push %rcx
    push %rdx
    push %rsi
    push %rdi
    push %rbp
    push %r8
    push %r9
    push %r10
    push %r11
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rsp, %r12
    mov %r12, %rdi
    and $-16, %rsp
    sub $512, %rsp
    mov 120(%r12), %r13
    cmp $32, %r13
    jae 1f
    cmp $2, %r13
    je 1f
    # Synchronous faults expose the interrupted vector image to native recovery.
    fxsave64 (%rsp)
1:  call base_trap
    cmp %r12, %rax
    je 3f
    fxsave64 (%rsp)
    cmp $0xf0, %r13               # cooperative switch trap
    je 2f
    lea BASE_IRQ_FX_SAVES(%rip), %rcx
    lock incq (%rcx,%r13,8)
2:  jmp resume_carrier
3:  mov %rax, %rsp
restore_trap:
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %r11
    pop %r10
    pop %r9
    pop %r8
    pop %rbp
    pop %rdi
    pop %rsi
    pop %rdx
    pop %rcx
    pop %rbx
    pop %rax
    add $16, %rsp
    iretq

# Cooperative calls use the ordinary SysV callee-save set. The tagged stack
# pointer distinguishes this layout from an interrupt frame. Both paths keep
# an aligned FX image below the frame and can resume either layout.
.global base_yield
.type base_yield,@function
base_yield:
    pushfq
    cli
    push %rbx
    push %rbp
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rsp,%r12
    lea 1(%r12),%rdi
    and $-16,%rsp
    sub $512,%rsp
    call base_cooperate
    lea 1(%r12),%rcx
    cmp %rcx,%rax
    je restore_cooperative
    fxsave64 (%rsp)
resume_carrier:
    mov %rax,%rcx
    and $-16,%rcx
    fxrstor64 -512(%rcx)
    test $1,%al
    jnz restore_cooperative
    mov %rax,%rsp
    jmp restore_trap
restore_cooperative:
    lea -1(%rax),%rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbp
    pop %rbx
    popfq
    ret
.size base_yield,.-base_yield

.section .rodata.traps,"a",@progbits
.balign 8
.global trap_table
trap_table:
.macro base_trap_address n
    .quad trap_\n
.endm
.set v, 0
.rept 256
    base_trap_address %v
    .set v, v+1
.endr

# Fat LTO appends other global_asm blocks to this assembler input.
.noaltmacro
