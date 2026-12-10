/* The preceding read-only page contains the TscClock and realtime anchors. */
.section .text
.type .Lmono,@function
.Lmono:
    leaq vvar(%rip), %r8
    lfence
    rdtsc
    shlq $32, %rdx
    orq %rdx, %rax
    subq 0(%r8), %rax
    jc .Lzero
    movl $1000000000, %ecx
    mulq %rcx
    cmpq 8(%r8), %rdx
    jae .Lmax
    divq 8(%r8)
    ret
.Lzero:
    xorl %eax, %eax
    ret
.Lmax:
    movq $-1, %rax
    ret

.Lwall:
    call .Lmono
    subq 24(%r8), %rax
    jae .Ladd_epoch
    xorl %eax, %eax
.Ladd_epoch:
    addq 16(%r8), %rax
    jc .Lmax
    ret

.globl __vdso_clock_gettime
.type __vdso_clock_gettime,@function
__vdso_clock_gettime:
    testl %edi, %edi
    je .Lrealtime
    cmpl $1, %edi
    je .Lmonotonic
    cmpl $4, %edi
    je .Lmonotonic
    cmpl $6, %edi
    je .Lmonotonic
    cmpl $7, %edi
    jne .Lclock_syscall
.Lmonotonic:
    call .Lmono
    jmp .Ltimespec
.Lrealtime:
    cmpq $0, vvar+32(%rip)
    je .Lclock_syscall
    call .Lwall
.Ltimespec:
    xorl %edx, %edx
    movl $1000000000, %ecx
    divq %rcx
    movq %rax, 0(%rsi)
    movq %rdx, 8(%rsi)
    xorl %eax, %eax
    ret
.Lclock_syscall:
    movl $228, %eax
    syscall
    ret
.size __vdso_clock_gettime, .-__vdso_clock_gettime

.globl __vdso_gettimeofday
.type __vdso_gettimeofday,@function
__vdso_gettimeofday:
    testq %rdi, %rdi
    je .Ltimezone
    cmpq $0, vvar+32(%rip)
    je .Ltimeofday_syscall
    call .Lwall
    xorl %edx, %edx
    movl $1000000000, %ecx
    divq %rcx
    movq %rax, 0(%rdi)
    movq %rdx, %rax
    xorl %edx, %edx
    movl $1000, %ecx
    divq %rcx
    movq %rax, 8(%rdi)
.Ltimezone:
    testq %rsi, %rsi
    je .Ldone
    movq $0, (%rsi)
.Ldone:
    xorl %eax, %eax
    ret
.Ltimeofday_syscall:
    movl $96, %eax
    syscall
    ret
.size __vdso_gettimeofday, .-__vdso_gettimeofday
.section .note.GNU-stack,"",@progbits
