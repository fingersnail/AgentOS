# Fixed position-independent ring 3 probes, copied into private RX frames.
.section .rodata.domain_samples,"a",@progbits
.global domain_sample_start, domain_sample_end
.global domain_sample_read, domain_sample_spin, domain_sample_fresh
.global domain_sample_shared
.global domain_sample_write, domain_sample_ud, domain_sample_finish
domain_sample_start:
    mov %cs,%ax
    and $3,%eax
    cmp $3,%eax
    jne bad
    mov $0x151f0,%eax
    movd %eax,%xmm5
    fld1
    movl $0x5f80,-4(%rsp)
    ldmxcsr -4(%rsp)
    lea message(%rip),%rdi
    mov $(message_end-message),%esi
    mov $7,%edx
    mov $11,%r10d
    mov $13,%r8d
    mov $17,%r9d
    # A legitimate user may clear its data selectors. The next invocation
    # must begin with the ABI's flat user selectors again.
    xor %eax,%eax
    mov %ax,%ds
    mov %ax,%es
    mov $0x71,%eax
    syscall
    cmp $(message_end-message),%rax
    jne bad
    mov %ds,%ax
    cmp $0x1b,%ax
    jne bad
    mov %es,%ax
    cmp $0x1b,%ax
    jne bad
    # Time a separate empty request so serial output and the FPU isolation
    # check on the first syscall do not contribute to the round trip.
    lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    mov %rax,%r13
    mov $0x74,%eax
    syscall
    lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    sub %r13,%rax
    mov %rax,%r13
    movd %xmm5,%eax
    cmp $0x151f0,%eax
    jne bad
    stmxcsr -4(%rsp)
    cmpl $0x5f80,-4(%rsp)
    jne bad
    fistpl -8(%rsp)
    cmpl $1,-8(%rsp)
    jne bad
    # r12 is a previously unmapped user page. Resume the same write after repair.
    movb $0x5a,(%r12)
    cmpb $0x5a,%fs:0
    jne bad
    int $0x80
    cmp $-38,%rax
    jne bad
    movzbl (%r12),%edi
    jmp domain_sample_finish
bad:
    ud2
message: .ascii "hello from ring 3"
message_end:

domain_sample_read:
    movzbl (%rsi),%edi
    jmp domain_sample_finish
domain_sample_write:
    movb $1,(%rsi)
    jmp domain_sample_finish
domain_sample_ud:
    ud2
domain_sample_spin:
    inc %rdi
    cmpb $0,(%rsi)
    je domain_sample_spin
    jmp domain_sample_finish
domain_sample_shared:
    movzbl (%rsi),%edi
    movd %edi,%xmm7                # retain the original byte across migration
    mov $0x72,%eax
    syscall
1:  movzbl (%rsi),%edi             # unmap interrupts this load on all workers
    cmp $0x99,%edi
    je 2f
    inc %r8
    jmp 1b
2:  movd %xmm7,%eax
    shl $8,%eax
    or %eax,%edi
    jmp domain_sample_finish
domain_sample_fresh:
    stmxcsr -4(%rsp)
    cmpl $0x1f80,-4(%rsp)
    jne bad
    movd %xmm5,%edi
domain_sample_finish:
    mov $-1,%rax
    syscall
    ud2
.global domain_sample_finish_end
domain_sample_finish_end:
.global domain_sample_thread
domain_sample_thread:
    push %r8                         # each execution has its own stack
    movzbl %fs:0,%eax
    movb %al,(%r13,%r8)
    movzbl %gs:0,%eax
    movb %al,4(%r13,%r8)
    lock incb (%r12)
1:  pause
    cmpb $4,(%r12)
    jne 1b
    lea 1(%r8),%rax
    and $3,%eax
    movzbl (%r13,%rax),%edx
    movb %dl,16(%r12,%r8)           # read the next thread's contribution
    movzbl 4(%r13,%rax),%edx
    movb %dl,20(%r12,%r8)
    lock incb 1(%r12)
    test %r8,%r8
    jne 3f
2:  pause
    cmpb $4,1(%r12)
    jne 2b
    mov $11,%eax                    # munmap(data, PAGE_SIZE)
    mov %r13,%rdi
    mov $4096,%esi
    syscall
3:  pause
    cmpb $1,2(%r12)
    jne 3b
    movzbl (%r13,%r8),%edi          # normal not-present fault; retry after remap
    pop %rax
    cmp %r8,%rax
    jne 4f
    movzbl %fs:0,%eax
    shl $8,%eax
    or %eax,%edi
    movzbl %gs:0,%eax
    shl $16,%eax
    or %eax,%edi
    jmp domain_sample_finish
4:  ud2
.global domain_cost_tick, domain_cost_switch, domain_cost_warm
domain_cost_tick:
    lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    mov %rax,%r15
    cmp $3,%r14d
    je 4f
    cmp $2,%r14d
    je 2f
    cmp $1,%r14d
    je 1f
    mov $0x76,%eax
    syscall
    jmp 4f
1:  movzbl (%rsi),%eax
    cmp $37,%eax
    jne bad
    jmp 4f
2:  movb $1,(%rsi)
4:  lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    sub %r15,%rax
    mov %rax,%rdi
    jmp domain_sample_finish
domain_cost_switch:
    mov $0x76,%eax
    syscall
    jmp domain_cost_switch
.global domain_cost_edges
domain_cost_edges:
    # R13 records arrival in user code. R14 preserves the previous departure
    # so the caller can inspect both stamps after the measured interval.
    lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    mov %rax,%r13
    mov %r12,%r14
    lfence
    rdtsc
    shl $32,%rdx
    or %rdx,%rax
    mov %rax,%r12
    mov $0x76,%eax
    syscall
    jmp domain_cost_edges
domain_cost_warm:
    xor %r9d,%r9d
1:  pause
    movzbl (%r12),%eax
    cmp $255,%eax
    je 2f
    cmp %al,%r9b
    je 1b
    cmpb $37,(%r13)
    jne bad
    mov %al,%r9b
    mov %al,8(%r12,%r8)
    jmp 1b
2:  xor %edi,%edi
    jmp domain_sample_finish
.global domain_sample_scalars
domain_sample_scalars:
    movq %r15,%xmm5
    mov %r12,%rax
    syscall
    mov %rax,%rdi
    test %r14,%r14
    jz 2f
    movb $1,(%r14)
1:  pause
    cmpb $0,1(%r14)
    je 1b
2:  mov %r13,%rax
    syscall
    mov %rax,%rdi
    movq %xmm5,%rsi
    cmp %r15,%rsi
    jne bad
    mov $-1,%rax
    syscall
domain_sample_end:
