// SysV x86-64. The fourth argument selects enhanced REP for forward
// transfers of at least two cache lines. No vector state is needed on entry.
.section .text.base_fill,"ax",@progbits
.globl base_fill
.type base_fill,@function
base_fill:
    mov r9, rdi
    movzx eax, sil
    cmp rdx, 128
    jb .Lfill_scalar
    test ecx, ecx
    jz .Lfill_words
    mov rcx, rdx
    rep stosb
    jmp .Lfill_done
.Lfill_words:
    movabs r8, 0x0101010101010101
    imul rax, r8
    mov rcx, rdx
    shr rcx, 3
    rep stosq
    and edx, 7
    jmp .Lfill_tail
.Lfill_scalar:
    cmp edx, 8
    jb .Lfill_tail
    movabs r8, 0x0101010101010101
    imul rax, r8
    lea rcx, [rdi + rdx - 8]
    mov [rcx], rax
.Lfill_qword:
    mov [rdi], rax
    add rdi, 8
    cmp rdi, rcx
    jb .Lfill_qword
    jmp .Lfill_done
.Lfill_tail:
    test edx, edx
    jz .Lfill_done
.Lfill_byte:
    mov [rdi], al
    inc rdi
    dec edx
    jnz .Lfill_byte
.Lfill_done:
    mov rax, r9
    ret
.size base_fill, .-base_fill

.section .text.base_copy,"ax",@progbits
.globl base_copy
.type base_copy,@function
base_copy:
    mov rax, rdi
    cmp rdx, 128
    jb .Lcopy_scalar
    test ecx, ecx
    jz .Lcopy_words
    mov rcx, rdx
    rep movsb
    ret
.Lcopy_words:
    mov rcx, rdx
    shr rcx, 3
    rep movsq
    and edx, 7
    jmp .Lcopy_tail
.Lcopy_scalar:
    cmp edx, 8
    jb .Lcopy_tail
.Lcopy_qword:
    mov r8, [rsi]
    mov [rdi], r8
    add rsi, 8
    add rdi, 8
    sub edx, 8
    cmp edx, 8
    jae .Lcopy_qword
.Lcopy_tail:
    test edx, edx
    jz .Lcopy_done
.Lcopy_byte:
    mov cl, [rsi]
    mov [rdi], cl
    inc rsi
    inc rdi
    dec edx
    jnz .Lcopy_byte
.Lcopy_done:
    ret
.size base_copy, .-base_copy

.section .text.base_move,"ax",@progbits
.globl base_move
.type base_move,@function
base_move:
    mov rax, rdi
    sub rax, rsi
    jz .Lmove_done
    cmp rax, rdx
    jae base_copy
    // Backwards overlap. Keep DF clear even while interrupted. Load the
    // whole group before storing so a one-byte overlap also works.
    lea rsi, [rsi + rdx]
    lea rdi, [rdi + rdx]
    mov rax, rdi
    sub rax, rdx
    cmp rdx, 32
    jb .Lmove_words
.Lmove_group:
    mov r8, [rsi - 8]
    mov r9, [rsi - 16]
    mov r10, [rsi - 24]
    mov r11, [rsi - 32]
    mov [rdi - 8], r8
    mov [rdi - 16], r9
    mov [rdi - 24], r10
    mov [rdi - 32], r11
    sub rsi, 32
    sub rdi, 32
    sub rdx, 32
    cmp rdx, 32
    jae .Lmove_group
.Lmove_words:
    cmp edx, 8
    jb .Lmove_tail
.Lmove_word:
    sub rsi, 8
    sub rdi, 8
    mov rcx, [rsi]
    mov [rdi], rcx
    sub edx, 8
    cmp edx, 8
    jae .Lmove_word
.Lmove_tail:
    test edx, edx
    jz .Lmove_ret
.Lmove_byte:
    dec rsi
    dec rdi
    mov cl, [rsi]
    mov [rdi], cl
    dec edx
    jnz .Lmove_byte
.Lmove_ret:
    ret
.Lmove_done:
    mov rax, rdi
    ret
.size base_move, .-base_move
