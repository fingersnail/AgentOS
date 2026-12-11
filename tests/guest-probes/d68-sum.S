# Freestanding Linux process. Sum the integers from the decimal argv[1] down to one.
.global _start
.text
_start:
    mov 16(%rsp), %rsi
    xor %ecx, %ecx
1:  movzbl (%rsi), %eax
    test %eax, %eax
    jz 2f
    imul $10, %rcx, %rcx
    lea -48(%rcx,%rax), %rcx
    inc %rsi
    jmp 1b
2:  xor %edi, %edi
3:  add %rcx, %rdi
    dec %rcx
    jne 3b
    and $127, %edi
    mov $60, %eax
    syscall
.section .note.GNU-stack,"",@progbits
