# Usage: redirect-stdin input executable argv0 [arg ...].
# Keep the target's original argument vector and environment across execve.
.global _start
.text
_start:
    mov (%rsp), %r12
    cmp $4, %r12
    jb failure
    mov 16(%rsp), %rdi
    xor %esi, %esi
    mov $2, %eax
    syscall
    test %rax, %rax
    js failure
    mov %eax, %ebx
    test %ebx, %ebx
    jz launch
    mov %ebx, %edi
    xor %esi, %esi
    mov $33, %eax
    syscall
    test %rax, %rax
    js failure
    mov %ebx, %edi
    mov $3, %eax
    syscall
launch:
    mov 24(%rsp), %rdi
    lea 32(%rsp), %rsi
    lea 16(%rsp,%r12,8), %rdx
    mov $59, %eax
    syscall
failure:
    mov $126, %edi
    mov $60, %eax
    syscall
.section .note.GNU-stack,"",@progbits
