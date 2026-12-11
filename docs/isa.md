# Program stream instruction set

Each fragment has one entry. Branches are local. At an exit the runtime saves the frame and consults the edge table. The ID hashes all original UTF-8 bytes with SHA-256, including comments and newlines. Instructions are zero-indexed and diagnostic lines start at one.

## Source syntax

Declare one item per line before labels and instructions. The required `.entry label` names the first instruction. Each `.exit name` allocates an open edge, numbered from zero in declaration order. Even `done` and `end` wait for a target. Declare interfaces with `.interface name (argument types) -> (result types)`. Use `()` for empty lists. Memory operands introduce regions.

Write one instruction per line. A separate `name:` labels the next instruction. Names are case-sensitive. Start with a Unicode letter or underscore, then optionally use letters, underscores, digits or periods. Labels, exits and environment names have separate namespaces. Each environment name has one target kind. Blank lines and trailing `#` comments are ignored. Decimal and hex (`0x`) literals span u64. Negative literals must fit i64.

## Registers and instructions

The frame carries eight 64-bit integer registers (`r8..r15`) and eight 128-bit vector registers (`xmm0..xmm7`) across boundaries. All start at zero. Trusted code manages the remaining registers, stack and control state.

G is an integer register, V a register or immediate, X a vector register and M a little-endian memory operand `[region + offset]`. The byte offset is unsigned or G and defaults to zero. The destination comes first.

| Instruction | Effect |
|---|---|
| `mov G, G`, `mov G, imm`, `mov G, M`, `mov M, G` | Copy 64 bits. A memory access covers eight bytes. |
| `movb G, M`, `movb M, G` | Load one byte and zero-extend it, or store the low byte of G. The last byte in a region is accessible. |
| `add G, V`, `sub G, V`, `imul G, V` | Add, subtract, or multiply and keep the low 64 bits. |
| `and G, V`, `or G, V`, `xor G, V` | Apply the bitwise operation. |
| `div G, V` | Write the unsigned quotient to G. A zero divisor pauses execution before writeback. |
| `shl G, V` (also `sal`), `shr G, V`, `sar G, V` | Shift left, logically right, or arithmetically right. Only the low six bits of the count are used. |
| `lea G, [base+index*scale+disp]` | Compute a 64-bit integer offset. Base and index are integer registers. Scale is 1, 2, 4, or 8. Displacement is a signed i32. The index and displacement are optional. |
| `movsd X, M`, `movsd M, X` | Load or store the low binary64 value. A load clears the upper 64 bits. |
| `addsd X, X`, `subsd X, X`, `mulsd X, X`, `divsd X, X` | Perform scalar double-precision arithmetic in the low lane and preserve the upper lane. SSE2 uses round-to-nearest, ties-to-even, with exceptions masked and subnormals preserved. |
| `movdqu X, X`, `movdqu X, M`, `movdqu M, X` | Copy 128 bits. Memory operands may be unaligned. |
| `paddq X, X`, `pxor X, X` | Add the two 64-bit lanes separately modulo 2^64, or XOR all 128 bits. |
| `xadd M, G`, `xchg M, G` | Atomically add G to memory or exchange G with memory. G receives the old memory value. Both operations are sequentially consistent and require eight-byte alignment. |
| `cmpxchg M, expectedG, newG` | Atomically store newG if the old value equals expectedG. In either case expectedG receives the old value. Requires eight-byte alignment and is sequentially consistent. |
| `cmp G, V`, `test G, V` | Compare operands or test their bitwise AND against zero. Both operands are preserved. A conditional branch may follow immediately. |
| `je label`, `jne label`, `jb label`, `jae label`, `jl label`, `jge label` | Branch on equality, inequality, unsigned below, unsigned at least, signed less than, or signed at least. Otherwise continue at the following instruction. |
| `jmp label` | Jump within the fragment. |
| `exit name` | Follow the named exit's edge. |
| `call.edge callee, continuation` | Push the current fragment hash and continuation exit index on the execution's call stack, then follow the callee edge. |
| `ret` | Follow the caller's continuation edge. At the top of an interface implementation, return the registers specified by its signature. At the top of a standalone activity, finish normally. |
| `call name (G, ...) -> (G, ...)` | Call the declared interface in the current environment. Read arguments and write returned values in order. Result registers must be distinct. Preserve the other registers and resume at the following instruction. |

Edge and stream interface calls share a nesting limit of 64. A 65th pauses with a `stream.fault` for `call stack overflow`.

Interfaces pass i64 and u64 as 64-bit patterns. Both signatures and argument counts must match. Trusted dispatch supplies agent, activity and environment. A pending call consumes its reply once. An open interface sends no request until bound.

Atomic writes are visible immediately. Completed writes survive faults and preemption. Each step versions the pages it dirtied.

## Using streams

`stream.submit(environment,text)` returns a 32-byte hash. Pass it to `stream.create(entry,environment)` to create a stream. `stream.start(flow,environment)` returns an activity ID. `stream.describe(activity)` reports the pause reason, location, and available actions. Filling an open edge or binding wakes an activity waiting there. Use `stream.repair(activity)` to retry a recoverable fault at the faulting instruction.

### Append and redirect

The first fragment reaches exit 0 with r8 set to 42. An open edge raises a code-missing fault. For fragment hashes A and B, `stream.edit(flow,A,0,"append",B)` connects that edge to B. Use `stream.edit(flow,A,0,"redirect",C)` to redirect an existing edge to a fragment C already in the stream. Edits take effect in order at fragment boundaries. Use `stream.edit(flow,B,0,"disconnect",[1])` to terminate at B's exit.

```stream
.entry add42
.exit next
add42:
    mov r8, 40
    mov r9, 2
    add r8, r9
    exit next
```

The second fragment increments r8 before comparing it. It produces 43 after the first fragment, or 3 when started with a zeroed frame.

```stream
.entry count
.exit done
count:
    mov r9, 1
    mov r10, 3
again:
    add r8, r9
    cmp r8, r10
    jb again
    exit done
```

### Bind and rebind a region

The fragment accesses bytes 8 through 15 of `result`. Submitting it declares an open region if that name is missing. Accessing the open region pauses the activity. Bind it with `env.bind(environment,"result",'{"kind":"new_region","length":16}')` to resume at the same instruction. Rebinding an existing name to `{"kind":"region","object":"existing-region-id","offset":0,"length":16}` selects the new object from the next fragment boundary. The region path names it in the file view. Instructions use its binding name.

```stream
.entry write
.exit done
write:
    mov r8, 17
    mov [result+8], r8
    mov r10, [result+8]
    exit done
```

### Byte loops, ASCII digits, and division

Parse two ASCII digits (48 to 57) from `input` into r8 and write two digits to `output`. The remainder is the dividend minus the quotient times the divisor.

```stream
.entry decimal
decimal:
    mov r8, 0
    mov r9, 0
digit:
    movb r10, [input+r9]
    sub r10, 48
    imul r8, 10
    add r8, r10
    add r9, 1
    cmp r9, 2
    jb digit
    mov r9, r8
    div r9, 10
    mov r10, r9
    imul r10, 10
    mov r11, r8
    sub r11, r10
    add r9, 48
    add r11, 48
    movb [output+0], r9
    movb [output+1], r11
    ret
```

### Call and implement an interface

Submit the following fragments separately. Bind `twice` with an `env.bind` stream target specifying the implementation stream, entry hash, environment, and matching signature. The implementation receives arguments in consecutive registers starting at r8 and returns results there with `ret`. The caller's result list places 42 in r10 and leaves r8 at 21.

```stream
.entry caller
.interface twice (u64) -> (u64)
.exit done
caller:
    mov r8, 21
    call twice (r8) -> (r10)
    exit done
```

```stream
.entry double
double:
    add r8, r8
    ret
```

<!-- end-stream-reference -->

## Verification and binding

Other activities can read a successful atomic write immediately. Preemption resumes after the completed instruction. A later fault preserves the write. When a step publishes dirty pages as a new version, those pages may include writes from other activities. Each dirty step publishes its own version. Earlier versions retain their contents. A forked trial writes to its own copy.

1. The verifier parses the entire fragment and checks declaration uniqueness, operand counts, register classes, addressing modes, and immediate ranges. It checks unreachable instructions too.
2. The entry must point to instruction zero. Every label must identify an instruction, and every jump must resolve within the fragment. A conditional branch must immediately follow `cmp` or `test`, with no intervening label. Flags are local to the fragment. The last instruction must be `jmp`, `exit`, `call.edge`, or `ret`. At least one exit, call exit, or return must be reachable from the entry.
3. Every exit used by `exit` or `call.edge` must be declared. Each declared exit must be referenced. A return uses the continuation exit declared by its caller. A fragment that uses only `ret` to leave needs no ordinary exit declaration.
4. For each memory access the verifier records the region, offset, width, and whether it writes. It resolves region and interface names in the environment, checks interface declarations, and records existing slot numbers. Missing names become open entries of the appropriate kind. Submission succeeds with open entries. Execution pauses only if it reaches one. A conflicting binding kind or signature rejects submission.
5. Byte ranges are half-open. A constant offset plus its width must fit in u64. For a bound region of known length, the verifier proves that the whole range fits, or rejects submission. For an open region it checks the range when the binding becomes available. On a new binding snapshot or when filling an open slot, trusted code rebuilds the memory view and pins the mapping before resuming. Constant accesses use the verified subrange directly. If rebinding makes the region too short, execution pauses on the affected access.
6. For a register offset, each access checks `length >= width` and then `offset <= length - width`, both unsigned, before forming the address. Atomic accesses also check final eight-byte alignment. A store that crosses the boundary writes no bytes.
7. Each explicit jump to its own or an earlier instruction index is a checkpoint. Only a taken edge checks the scheduling flag. If set, the runtime saves the frame, yields the CPU, and resumes at the chosen target. Every loop within a fragment traverses such an edge.

Submission diagnostics report the reason and a one-based line and column. Columns count Unicode characters. Syntax errors point to the token. Whole-instruction errors point to the instruction at the start of the line. At run time, an out-of-bounds access, integer division by zero, or misaligned atomic access pauses the activity and emits a stream fault with the instruction index. The faulting instruction has not written its result. Earlier instructions retain their effects. Open regions and interfaces raise environment-missing faults. Open edges raise code-missing faults.

## x86-64 entry and return

Layer 0 enters the translated entry point or resume entry using the System V AMD64 calling convention. It enables SSE2 and configures MXCSR as described above.

| Register | Argument supplied by trusted code |
|---|---|
| RDI | Address of the 192-byte activity frame. Offsets 0 through 63 hold r8 through r15. Starting at offset 64, the frame holds xmm0 through xmm7. Entry and exit use the same layout. |
| RSI | Array of memory views for the current snapshot. Each memory instruction, in source order, has one 16-byte entry containing a 64-bit base and byte count. Dynamic offsets use the whole region. Constant offsets use the verified subrange. A zero base with count 0 means open. A zero base with count 1 means the constant subrange is out of bounds. |
| RDX | Address of the yield flag byte. A nonzero value requests a yield at the next taken backward edge. |

Translated code loads the frame and operates directly on r8 through r15 and xmm0 through xmm7. Templates use RAX, RCX, and RDX as temporary registers. RDI and RSI retain trusted arguments. Every stop path saves all sixteen registers before returning. Entry offsets must come from the translation of the corresponding fragment. A resume index must identify a published resume point. Layer 0 maintains the view count, mappings, and lifetimes. It keeps regions separate from the frame, view table, stack, and executable pages, and switches code pages from writable to executable after generation. Templates embed no environment IDs, object addresses, or current edge targets, so the same fragment hash can reuse machine code across environments.

RAX encodes the stop kind in the upper 32 bits and its payload in the lower 32 bits. For an ordinary exit, RAX is simply the exit index.

| Upper bits | Stop kind | Lower bits |
|---:|---|---|
| 0 | Exit | Exit index |
| 1 | Edge call | Instruction index identifying the callee and continuation exits |
| 2 | Return | Instruction index |
| 3 | Interface call | Instruction index identifying the name and argument/result mapping |
| 4 | Yield | Target index of the taken branch |
| 5 | Open region | Memory instruction index |
| 6 | Out-of-bounds access | Memory instruction index |
| 7 | Integer division by zero | Division instruction index |
| 8 | Misaligned atomic access | Memory instruction index |
| 9 | Record a write | Index of the completed store |
| 10 | Record an exit location | Index of the executed exit instruction, which identifies the exit |

## Executable examples

This fragment loads the first word of `data`, increments it until the unsigned result reaches at least 3, and writes it back. If the region is open, the first load waits. The loop can yield and resume at its backward edge.

```stream
.entry start
.exit next
start:
    mov r8, [data + 0]
    mov r9, 1
    mov r10, 3
loop:
    add r8, r9
    cmp r8, r10
    jb loop
    mov [data + 0], r8
    exit next
```

An interface call and an edge call each have an explicit continuation.

```stream
.entry main
.exit child
.exit after
.interface aggregate (u64) -> (i64)
main:
    call aggregate (r8) -> (r9)
    call.edge child, after
```

```stream
.entry child
child:
    ret
```

The following fragments fail verification because they use an invalid address, an unknown label, and an incorrect interface argument count, respectively.

```stream-error
.entry start
.exit next
start:
    mov r8, [r9]
    exit next
```

```stream-error
.entry start
.exit next
start:
    jmp elsewhere
    exit next
```

```stream-error
.entry start
.exit next
.interface aggregate (u64) -> (i64)
start:
    call aggregate () -> (r9)
    exit next
```
