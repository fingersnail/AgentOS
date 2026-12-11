/* Inspect a fresh stack page before any nested call can use it. */
.text
.globl fresh_stack_zero
.type fresh_stack_zero, @function
fresh_stack_zero:
    subq $32768, %rsp
    movq %rsp, %rdi
    movl $4096, %ecx
    xorl %eax, %eax
    repe scasb
    sete %al
    addq $32768, %rsp
    ret
.size fresh_stack_zero, .-fresh_stack_zero
.section .note.GNU-stack,"",@progbits
