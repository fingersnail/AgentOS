# The upper supervisor alias is installed in both CR3s. Only this assembly
# executes with the user root active at CPL0. No user pointer is dereferenced.
.section .text.domain,"ax",@progbits
.set HIGH, 0xffff800000000000
.altmacro
.macro push_gp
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
.endm
.macro pop_gp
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
.endm

.global domain_enter
domain_enter:
    push %rbx
    push %rbp
    push %r12
    push %r13
    push %r14
    push %r15
    sub $520,%rsp
    fxsave64 (%rsp)
    mov %rsp,(%rcx)                 # kernel continuation, with IF masked
    mov %rdx,%r10                   # XRSTOR uses EDX:EAX as its mask
    cmp $2,%r9
    je 1f
    fxrstor64 (%rsi)
    jmp 2f
1:  mov $3,%eax
    xor %edx,%edx
    xrstor64 (%rsi)
2:
    movabs $(domain_high_enter+HIGH),%rax
    jmp *%rax
domain_high_enter:
    mov %r10,%cr3
    mov %rdi,%rsp                   # high trusted copy of the checked frame
    test %r8,%r8
    jnz domain_sysret
    pop_gp
    add $16,%rsp
    iretq
domain_sysret:
    pop_gp
    # The Rust gate checked RCX == RIP and R11 == sanitized RFLAGS.
    mov 40(%rsp),%rsp               # RSP (NMI still uses IST1)
    sysretq

.macro vector n
domain_vector_\n:
    .if !(\n == 8 || \n == 10 || \n == 11 || \n == 12 || \n == 13 || \n == 14 || \n == 17 || \n == 21 || \n == 29 || \n == 30)
    pushq $0
    .endif
    pushq $\n
    jmp domain_vector_entry
.endm
.set i,0
.rept 256
    vector %i
    .set i,i+1
.endr

domain_vector_entry:
    testb $3,24(%rsp)               # user CS in the normalized hardware frame
    jnz domain_common
    cmpq $0,16(%rsp)                # NMI inside the high CR3/stack transition
    js domain_common
    jmp *domain_kernel_handler(%rip) # ordinary low kernel RIP, kernel CR3 active

# Each CPU has its own LSTAR target. Both operands are RIP-relative in the
# supervisor alias, so there is no dependency on a user stack, FS or GS.
.macro syscall_stub n
domain_sys_\n:
    mov %rsp,domain_sys_slots+16*\n+8(%rip)
    mov domain_sys_slots+16*\n(%rip),%rsp
    pushq $0x1b
    pushq domain_sys_slots+16*\n+8(%rip)
    jmp domain_syscall_entry
.endm
.set i,0
.rept 32
    syscall_stub %i
    .set i,i+1
.endr

domain_syscall_entry:
    # The top two words on this CPU's supervisor stack are user RSP and SS.
    # FMASK disabled interrupts; an NMI always uses its own IST.
    cmpq $0,16+{count}(%rsp)
    je .Lsys_slow
    cmpb $0,base_cpu_measure_active(%rip)
    jne .Lsys_slow
    push %rdi
    push %rsi
    push %rdx
    # Apply the normal return gate to the hardware continuation. Keep unusual
    # flags, addresses and data selectors on the full validation/restore path.
    mov %rcx,%rdi
    or 24(%rsp),%rdi
    shr $47,%rdi
    jnz .Lscalar_miss
    testq $~0xed7,%r11
    jnz .Lscalar_miss
    test $0x200,%r11d
    jz .Lscalar_miss
    mov %ds,%di
    cmp $0x1b,%di
    jne .Lscalar_miss
    mov %es,%di
    cmp $0x1b,%di
    jne .Lscalar_miss
    mov %fs,%di
    mov %gs,%si
    or %si,%di
    jnz .Lscalar_miss

    mov 40+{guard_count}(%rsp),%rsi
    lea 40+{guards}(%rsp),%rdi
    test %rsi,%rsi
    jz .Lscalar_find
.Lscalar_guard:
    # Naturally aligned x86 loads acquire the runtime's atomic publications.
    # The installation code supplies only pinned supervisor aliases.
    mov (%rdi),%rdx
    cmpq $4,16(%rdi)
    je .Lscalar_guard32
    mov (%rdx),%rdx
    jmp .Lscalar_compare
.Lscalar_guard32:
    mov (%rdx),%edx
.Lscalar_compare:
    cmp 8(%rdi),%rdx
    jne .Lscalar_miss
    add $24,%rdi
    dec %rsi
    jnz .Lscalar_guard
.Lscalar_find:
    mov 40+{count}(%rsp),%rsi
    lea 40+{calls}(%rsp),%rdi
.Lscalar_next:
    cmp (%rdi),%rax
    je .Lscalar_reply
    add $16,%rdi
    dec %rsi
    jnz .Lscalar_next
.Lscalar_miss:
    pop %rdx
    pop %rsi
    pop %rdi
.Lsys_slow:
    push %r11
    pushq $0x23
    push %rcx
    pushq $0
    pushq $256
    jmp domain_syscall_exit
.Lscalar_reply:
    mov 8(%rdi),%rax
    pop %rdx
    pop %rsi
    pop %rdi
    mov (%rsp),%rsp
    sysretq

domain_common:
    push_gp
    mov %rsp,%r12                   # TrapFrame in trusted stack memory
    mov %cr3,%r13
    # Registers are saved, but the user root still maps only the supervisor
    # alias. Read this CPU's trusted root through a RIP-relative table.
    cmpb $2,base_cpu_id_source(%rip)
    jne 3f
    rdpid %rax
    jmp 5f
3:  cmpb $1,base_cpu_id_source(%rip)
    jne 4f
    rdtscp
    mov %ecx,%eax
    jmp 5f
4:  mov base_topology_leaf(%rip),%eax
    xorl %ecx,%ecx
    cpuid
    cmpl $1,base_topology_leaf(%rip)
    jne 6f
    mov %ebx,%edx
    shr $24,%edx
6:  lea base_apic_ids(%rip),%rcx
    xor %eax,%eax
7:  cmp (%rcx,%rax,4),%edx
    je 5f
    inc %eax
    cmp $32,%eax
    jb 7b
    ud2
5:  lea base_kernel_roots(%rip),%rdx
    mov (%rdx,%rax,8),%rax
    test $0xfff,%r13d               # any user PCID can retain kernel tag 0
    jz 1f
    bts $63,%rax
    bts $63,%r13                    # retain the interrupted user PCID on NMI return
1:
    mov %rax,%cr3
    pushq $2                        # clear DF, AC, TF, IF before Rust
    popfq
    and $-16,%rsp
    jmp domain_call

domain_syscall_exit:
    push_gp
    mov %rsp,%r12
    # SYSCALL applied FMASK and the fixed supervisor stack is 16-byte
    # aligned. A synchronous exit always returns to the kernel continuation.
    # Interrupts and nested NMIs use domain_common to retain their actual CR3.
    mov 192(%r12),%rax             # kernel root with this CPU's PCID policy
    mov %rax,%cr3
    mov 184(%r12),%rax             # SysSave above the fixed syscall frame
    test %rax,%rax
    jz domain_call
    mov 176(%r12),%rsi             # kernel address, used only after changing CR3
    cmp $2,%rax
    je domain_save_incremental
    fxsave64 (%rsi)
    jmp domain_saved
domain_save_incremental:
    mov $3,%eax
    xor %edx,%edx
    xsaveopt64 (%rsi)
domain_saved:
    # A synchronous exit always resumes the kernel caller. Return its trusted
    # frame for decoding there, after restoring the caller's FP environment.
    mov 200(%r12),%rax             # SysSave.landing in the supervisor stack
    mov (%rax),%rsp
    mov %r12,%rax
    jmp domain_restore_kernel
domain_call:
    mov %r12,%rdi
    movabs $domain_handle,%rax
    call *%rax
    test %rax,%rax
    jnz domain_leave
    # NMI and device IRQs return through the exact interrupted root, including
    # an NMI taken inside a syscall landing or CR3 transition.
    mov %r13,%cr3
    mov %r12,%rsp
    pop_gp
    add $16,%rsp
    iretq
domain_leave:
    fxsave64 (%rdx)
    mov %rax,%rsp
    xor %eax,%eax                  # the generic handler decoded this exit
domain_restore_kernel:
    fxrstor64 (%rsp)
    add $520,%rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbp
    pop %rbx
    ret

.section .rodata.domain,"a",@progbits
.balign 8
domain_kernel_handler: .quad trap_common
.balign 8
.global domain_vectors
domain_vectors:
.macro addr n
    .quad domain_vector_\n
.endm
.set i,0
.rept 256
    addr %i
    .set i,i+1
.endr
.global domain_syscalls
domain_syscalls:
.macro syscall_addr n
    .quad domain_sys_\n
.endm
.set i,0
.rept 32
    syscall_addr %i
    .set i,i+1
.endr
.section .bss.domain,"aw",@nobits
.balign 16
.global domain_sys_slots
domain_sys_slots: .skip 16*32

# Fat LTO appends other global_asm blocks to this assembler input.
.noaltmacro
