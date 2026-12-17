//! One Multiboot input, one dispatch, one debugcon reply. No disk or network driver.
#![no_std]
#![no_main]

use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicUsize, Ordering};

// Map the low GiB using 2 MiB pages. Pass the Multiboot info pointer in edi.
global_asm!(
    r#"
.section .multiboot,"ax"
.balign 4
.long 0x1badb002, 0, -0x1badb002
.code32
.global _start
_start:
    cli
    cld
    mov edi, ebx
    mov eax, offset pdpt
    or eax, 3
    mov [pml4], eax
    mov eax, offset pd
    or eax, 3
    mov [pdpt], eax
    xor ecx, ecx
1:
    mov eax, ecx
    shl eax, 21
    or eax, 0x83
    mov [pd + 8*ecx], eax
    inc ecx
    cmp ecx, 512
    jne 1b
    mov eax, cr4
    or eax, 0x20
    mov cr4, eax
    mov eax, offset pml4
    mov cr3, eax
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x100
    wrmsr
    lgdt [gdtr]
    mov eax, cr0
    or eax, 0x80000000
    mov cr0, eax
    .byte 0xea
    .long long_start
    .short 8
.balign 8
gdt:
    .quad 0, 0x00af9a000000ffff, 0x00cf92000000ffff
gdtr:
    .short 23
    .long gdt
.code64
long_start:
    mov ax, 16
    mov ds, ax
    mov es, ax
    mov ss, ax
    lea rsp, [rip + stack_top]
    call probe
    ud2
.section .bss,"aw",@nobits
.balign 4096
pml4: .skip 4096
pdpt: .skip 4096
pd: .skip 4096
.skip 2097152
stack_top:
"#
);

// A fresh VM owns the whole heap for one request. Its initrd is below the heap.
struct Arena;
static TOP: AtomicUsize = AtomicUsize::new(32 << 20);
#[global_allocator]
static ARENA: Arena = Arena;

unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = TOP.load(Ordering::Relaxed).next_multiple_of(layout.align());
        match ptr.checked_add(layout.size()) {
            Some(end) if end <= 120 << 20 => {
                TOP.store(end, Ordering::Relaxed);
                ptr as *mut u8
            }
            _ => core::ptr::null_mut(),
        }
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

fn exit(code: u8) -> ! {
    unsafe { asm!("out dx, al", "ud2", in("dx") 0xf4u16, in("al") code, options(noreturn)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(0x11)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn probe(info: *const u32) -> ! {
    let request = unsafe {
        assert!(*info & 8 != 0 && *info.add(5) == 1);
        let module = *info.add(6) as *const u32;
        let (begin, end) = (*module as usize, *module.add(1) as usize);
        assert!(begin > 0 && begin < end && end <= 32 << 20);
        core::slice::from_raw_parts(begin as *const u8, end - begin)
    };
    #[cfg(not(feature = "package"))]
    let response = subject::dispatch(request);
    #[cfg(feature = "package")]
    let response = match subject::invoke(request) {
        Some(bytes) => bytes,
        None => exit(0x12),
    };
    for byte in response {
        unsafe { asm!("out dx, al", in("dx") 0xe9u16, in("al") byte) }
    }
    exit(0x10)
}
