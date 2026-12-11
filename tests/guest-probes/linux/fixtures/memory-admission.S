.global _start
.text
_start:
    # libc checks clone3 before falling back, including at the waterline.
    mov $435, %eax
    syscall
    cmp $-38, %rax
    jne bad
    cmpq $2, (%rsp)
    jb ordinary
    mov 16(%rsp), %rax
    cmpb $'w', (%rax)
    je writer

    # Commit a private working set through actual user faults. Keep it
    # attached until the next mmap fails and this process exits.
    mov $16777216, %esi
    call anon
    test %rax, %rax
    js bad
    mov $4096, %ecx
warm:
    movb $1, (%rax)
    add $4096, %rax
    loop warm
    call checkpoint
ordinary:
    mov $4096, %esi
    call anon
    test %rax, %rax
    js failed
    lea checked(%rip), %rsi
    mov $8, %edx
    call write_stdout
    cmp $8, %rax
    jne bad
    xor %edi, %edi
    jmp finish

writer:
    # Enter pressure with code and stack resident. A rejected exclusive
    # create must leave the path available when this task resumes.
    call checkpoint
    call create_file
    cmp $-12, %rax
    jne bad
    lea pending(%rip), %rsi
    mov $7, %edx
    call write_stdout
    cmp $-12, %rax
    jne bad
    mov $24, %eax
    syscall
    call create_file
    test %rax, %rax
    js bad
    mov %eax, %edi
    mov $3, %eax
    syscall
    test %rax, %rax
    jne bad
    lea pending(%rip), %rsi
    mov $7, %edx
    call write_stdout
    cmp $7, %rax
    jne bad
    mov $1, %edi
    mov $74, %eax
    syscall
    test %rax, %rax
    jne bad
    jmp ordinary

# sched_yield takes no arguments. Publish its return PC in rdi so the
# driver can recognize exactly this stop in the activity's saved registers.
checkpoint:
    lea resumed(%rip), %rdi
    mov $24, %eax
    syscall
resumed:
    ret

anon:
    mov $9, %eax
    xor %edi, %edi
    mov $3, %edx
    mov $0x22, %r10d
    mov $-1, %r8
    xor %r9d, %r9d
    syscall
    ret
create_file:
    mov $2, %eax
    lea path(%rip), %rdi
    mov $0302, %esi
    mov $0600, %edx
    syscall
    ret
write_stdout:
    mov $1, %eax
    mov $1, %edi
    syscall
    ret
bad:
    mov $99, %edi
    jmp finish
failed:
    neg %eax
    mov %eax, %edi
finish:
    mov $60, %eax
    syscall
path: .asciz "/tmp/admission"
pending: .ascii "pending"
checked: .ascii "checked\n"
.section .note.GNU-stack,"",@progbits
