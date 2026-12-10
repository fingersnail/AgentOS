# NativeFrame stays in R8..R15 / XMM0..7 between verified bodies. RSI
# is the pinned Dispatch, RCX the checkpoint byte, RDI the root spill frame.
.section .text.stream_direct,"ax",@progbits
.macro stamp field, timed
.if \timed
    lfence
    rdtsc
    shl $32, %rdx
    or %rdx, %rax
    mov %rax, \field(%r15)
.endif
.endm

.macro guard node, scratch, spill
    mov 32(\node), %rax
    mov (%rax), %rax
    mov 40(\node), \scratch
    cmp (\scratch), %rax
    jne \spill
    mov 48(\node), %rax
    mov (%rax), %rax
    cmp 56(\node), %rax
    jne \spill
.endm

.macro slot node
    add 8(\node), %rax
    shl $5, %rax
    add 16(%rsi), %rax
    mov %rax, %r13
.endm

.macro save frame
    mov %r8, 0(\frame)
    mov %r9, 8(\frame)
    mov %r10, 16(\frame)
    mov %r11, 24(\frame)
    # R12..R15 are dispatcher temporaries; their guest lanes are on the stack.
    mov 24(%rsp), %rax
    mov %rax, 32(\frame)
    mov 16(%rsp), %rax
    mov %rax, 40(\frame)
    mov 8(%rsp), %rax
    mov %rax, 48(\frame)
    mov 0(%rsp), %rax
    mov %rax, 56(\frame)
    movdqu %xmm0, 64(\frame)
    movdqu %xmm1, 80(\frame)
    movdqu %xmm2, 96(\frame)
    movdqu %xmm3, 112(\frame)
    movdqu %xmm4, 128(\frame)
    movdqu %xmm5, 144(\frame)
    movdqu %xmm6, 160(\frame)
    movdqu %xmm7, 176(\frame)
.endm

.macro argument index, reg
    movzbl 16+\index(%r13), %eax
    mov (%rdx,%rax), \reg
.endm

.macro result index, reg
    movzbl 24+\index(%r13), %eax
    mov \reg, (%rdx,%rax)
.endm

.macro stacked_argument index, offset
    movzbl 16+\index(%r13), %eax
    mov (%rdx,%rax), %rax
    mov %rax, \offset(%rsp)
.endm

.macro stacked_result index, offset
    movzbl 24+\index(%r13), %eax
    mov \offset(%rsp), %r8
    mov %r8, (%rdx,%rax)
.endm

.macro restore
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbx
    pop %rbp
.endm

# Keep the entry and taken word-call targets on cache-line boundaries in both
# specializations. Unrelated text then cannot shift these blocks across a line.
.macro transfer symbol, timed, paged=0
.global \symbol
.type \symbol,@function
.p2align 6
\symbol:
    push %rbp
    push %rbx
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rax, %rbp                     # original stop, including its PC
    mov 24(%rsi), %rbx                 # Trace
    mov (%rbx), %rax
    cmp $32, %rax
    jae .Lspill\@
    shl $5, %rax
    lea 24(%rbx,%rax), %r15            # next transfer record
    stamp 16, \timed
    cmpb $0, (%rcx)
    jne .Lcheckpoint\@
    mov 16(%rbx), %rax
    mov %eax, (%r15)
    mov %rbp, 8(%r15)
    shl $6, %rax
    add 8(%rsi), %rax
    mov %rax, %r12                     # source Node
    guard %r12, %r14, .Lspill\@
    mov %rbp, %rdx
    shr $32, %rdx
    cmp $2, %edx
    je .Lreturn\@
    cmp $3, %edx
    je .Lroute\@
    cmp $10, %edx
    jne .Lspill\@
.p2align 6
.Lroute\@:
    mov %ebp, %eax
    cmp 16(%r12), %rax
    jae .Lspill\@
    slot %r12
    cmpl $14, 4(%r13)
    je .Lclock\@
    cmp 4(%r13), %edx
    jne .Lspill\@
    mov (%r13), %eax
    shl $6, %rax
    add 8(%rsi), %rax
    mov %rax, %r14                     # admitted destination
    guard %r14, %rdx, .Lspill\@
    cmpl $3, 4(%r13)
    jne .Ledge\@
    mov 8(%rbx), %rax
    cmp $8, %rax
    jae .Lspill\@
    imul $216, %rax, %rax
    lea 1048(%rbx,%rax), %rdx          # SavedCall
    save %rdx
    movq $0, 192(%rdx)
    mov 24(%r12), %eax
    mov %eax, 200(%rdx)
    mov %ebp, 204(%rdx)
    mov 16(%r15), %rax
    mov %rax, 208(%rdx)
    argument 0, %r8
    argument 1, %r9
    argument 2, %r10
    argument 3, %r11
    stacked_argument 4, 24
    stacked_argument 5, 16
    stacked_argument 6, 8
    stacked_argument 7, 0
    pxor %xmm0, %xmm0
    pxor %xmm1, %xmm1
    pxor %xmm2, %xmm2
    pxor %xmm3, %xmm3
    pxor %xmm4, %xmm4
    pxor %xmm5, %xmm5
    pxor %xmm6, %xmm6
    pxor %xmm7, %xmm7
    incq 8(%rbx)
.Ledge\@:
    mov (%r14), %rbp                   # verified body entry
    jmp .Lcommit\@
.p2align 6
.Lclock\@:
    cmp $3, %edx                       # only a verified interface-call stop
    jne .Lspill\@
    mov (%r13), %eax
    shl $5, %rax
    add 56(%rsi), %rax                  # epoch, frequency and fixed-point multiplier
    mov %rax, %r14
    lfence
    rdtsc
    shl $32, %rdx
    or %rdx, %rax
    sub (%r14), %rax
    jb .Lbefore_epoch\@
    cmpq $0, 16(%r14)
    je .Ldivide\@
    imul $1000000000, %rax, %rbp        # low half of ticks * 1e9
    mulq 16(%r14)
    mov %rdx, %rax                      # floor(ticks * multiplier / 2^64)
    imul 8(%r14), %rdx
    sub %rdx, %rbp                      # exact remainder, at most 2*frequency-1
    cmp 8(%r14), %rbp
    sbb $-1, %rax                       # round up precisely when remainder >= frequency
    jmp .Lclock_result\@
.p2align 6
.Ldivide\@:
    mov $1000000000, %edx
    mul %rdx                            # same u128 product as TscClock::nanoseconds
    cmp 8(%r14), %rdx
    jae .Lclock_max\@
    divq 8(%r14)
    jmp .Lclock_result\@
.Lbefore_epoch\@:
    xor %eax, %eax
    jmp .Lclock_result\@
.Lclock_max\@:
    mov $-1, %rax
.p2align 6
.Lclock_result\@:
    # With the low lanes pushed, offset XOR 24 chooses the stack slot of
    # any architectural word register, including the four saved high lanes.
    push %r8
    push %r9
    push %r10
    push %r11
    movzbl 24(%r13), %edx
    xor $24, %edx
    mov %rax, (%rsp,%rdx)
    pop %r11
    pop %r10
    pop %r9
    pop %r8
    mov 8(%r15), %ebp
    inc %ebp
    mov %ebp, 8(%r15)
    movl $14, 12(%r15)                  # WordReturned(continuation PC)
    mov %r12, %r14                      # still in the bound caller
    mov 8(%r13), %rbp
    jmp .Lcommit\@
.Lreturn\@:
    mov 8(%rbx), %rax
    test %rax, %rax
    jz .Lspill\@                          # root return goes to its ordinary caller
    dec %rax
    imul $216, %rax, %rax
    lea 1048(%rbx,%rax), %rdx
    mov 200(%rdx), %eax
    shl $6, %rax
    add 8(%rsi), %rax
    mov %rax, %r14                     # saved caller
    guard %r14, %r12, .Lspill\@
    mov 204(%rdx), %eax
    lea 1(%rax), %r12d
    mov %r12d, 8(%r15)                 # Return record carries the caller's next PC
    slot %r14
    result 0, %r8
    result 1, %r9
    result 2, %r10
    result 3, %r11
    stacked_result 4, 24
    stacked_result 5, 16
    stacked_result 6, 8
    stacked_result 7, 0
    mov 0(%rdx), %r8
    mov 8(%rdx), %r9
    mov 16(%rdx), %r10
    mov 24(%rdx), %r11
    mov 32(%rdx), %rax
    mov %rax, 24(%rsp)
    mov 40(%rdx), %rax
    mov %rax, 16(%rsp)
    mov 48(%rdx), %rax
    mov %rax, 8(%rsp)
    mov 56(%rdx), %rax
    mov %rax, 0(%rsp)
    movdqu 64(%rdx), %xmm0
    movdqu 80(%rdx), %xmm1
    movdqu 96(%rdx), %xmm2
    movdqu 112(%rdx), %xmm3
    movdqu 128(%rdx), %xmm4
    movdqu 144(%rdx), %xmm5
    movdqu 160(%rdx), %xmm6
    movdqu 176(%rdx), %xmm7
    mov 208(%rdx), %rax
    mov %rax, 16(%r15)                 # measure from the paired call
    mov 8(%r13), %rbp                  # verified continuation
    decq 8(%rbx)
.p2align 6
.Lcommit\@:
    mov 24(%r14), %rax
    mov %eax, 4(%r15)
    mov %rax, 16(%rbx)
    incq (%rbx)
    stamp 24, \timed
    cmpq $32, (%rbx)
    jne .Lbody\@
    # The destination is already committed. Return there before running its
    # first instruction so draining a full trace never dispatches an extra edge.
    save %rdi
    movabs $0xd00000000, %rax
    restore
    ret
.p2align 6
.Lbody\@:
.if \paged
    # A first visit can need descriptors. The trace already owns the transfer.
    mov 40(%rsi), %rdx
    mov 16(%rbx), %rax
    cmpq $0, (%rdx,%rax,8)
    jne .Lprepared\@
    save %rdi
    mov $-1, %rax
    restore
    ret
.Lprepared\@:
.endif
    mov %rbp, %rax
    restore
    jmp *%rax
.Lcheckpoint\@:
    # Yield before committing an exit or call. On resume the same transfer PC
    # is checked against the current graph, with no replay of the source body.
    mov %rbp, %rdx
    shr $32, %rdx
    cmp $10, %edx
    je .Lyield\@
    cmp $3, %edx
    je .Lyield\@
    cmp $2, %edx
    jne .Lspill\@                       # preserve faults, stores and other stops
.Lyield\@:
    mov %ebp, %eax
    movabs $0x400000000, %rbp            # Yield(source PC)
    or %rax, %rbp
.Lspill\@:
    save %rdi
    mov %rbp, %rax
    restore
    ret
.size \symbol, .-\symbol
.endm

transfer stream_direct_transfer, 0
transfer stream_direct_transfer_timed, 1

transfer stream_paged_transfer, 0, 1
transfer stream_paged_transfer_timed, 1, 1
