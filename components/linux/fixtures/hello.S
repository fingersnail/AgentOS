.global _start
.text
_start:
    mov $1, %eax
    mov $1, %edi
    lea greeting(%rip), %rsi
    mov $13, %edx
    syscall
    mov $60, %eax
    xor %edi, %edi
    syscall
.section .rodata
greeting: .ascii "hello, linux\n"
.section .note.GNU-stack,"",@progbits
