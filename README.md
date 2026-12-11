# AgentOS

**A bare-metal operating system kernel rebuilt around AI agents.**

`AgentOS` moves the agent harness into the kernel. Instead of running AI agents as heavy user-space processes inside static sandboxes, `AgentOS` centers the OS on three native abstractions: **Agents & Activities**, **Live Program Streams**, and **On-Demand Environments**.

---

## Why AgentOS?

### The Legacy Stack Was Built for Human Programmers

Conventional operating systems stack many rigid layers between hardware and application intent:

```text
Hardware → Page Tables & Processes → VFS / FDs / Syscalls → libc & Dynamic Linker
         → Interpreters & Runtimes → Containers & Sandboxes → User-Space Agent Harnesses
```

This deep stack exists because humans write software slowly ahead of time, ship pre-compiled static binaries, and rely on coarse POSIX boundaries to isolate and connect separate programs.

### AI Agents Flatten OS System Abstractions

When AI agents, rather than static human-written programs, become the primary workloads on a host, that tall stack turns into overhead. Agent workloads naturally **flatten** these layers:

1. **Processes + user-space event loops → native agents and subscriptions.**
   Real multi-agent systems run hundreds or thousands of workers that spend most of their time idle and wake in bursts on events. Keeping one heavy CLI process per agent wastes large amounts of memory and kernel threads while waiting; multiplexing agents inside user-space event loops keeps agent identities and wait dependencies opaque to the OS kernel.

2. **Shells + interpreters + subprocess pipelines → live native program streams.**
   Agents do not execute fixed binaries; they generate, inspect, and revise code step by step at runtime, and modern AI systems can already synthesize low-level code directly. Spawning a fresh subprocess, starting an interpreter, and passing intermediate state through files on every step wastes far more time than translating small fragments directly into native execution over live in-memory state.

3. **Fragmented POSIX tables + static sandboxes + tool protocols → one on-demand environment.**
   Traditional OSes split bindings across page tables, file descriptors, mount namespaces, syscall tables, dynamic linkers, and device tables, and agent stacks add a separate user-space tool protocol (such as MCP) for models. Because conventional sandboxes initialize dependencies up front, hitting a missing file, package, or tool causes errors and forces a full restart. For an agent, all of these collapse into a single dynamic `name → memory region | callable interface` binding table that serves both native code and model tool calls, pausing in place and binding missing resources on demand.

`AgentOS` turns this flattening into a kernel design (**Harness as OS**). Routine mechanisms such as event matching, wake-ups, fragment dispatch, and binding lookups stay fixed, deterministic kernel code that never waits on an LLM. Agents wake asynchronously only when judgment, code generation, or environment changes are needed.

---

## Interface

`AgentOS` has no traditional desktop or pre-installed GUI apps. Users connect through a browser served directly by the kernel's web gateway: the left pane is a terminal-style conversation with the facade agent, and the right pane renders interactive web views generated on demand by agents, routing clicks and inputs back into the kernel as events.

![AgentOS web interface](assets/ui-demo.png)

### A vision for task-based interfaces

We envision an interface that takes shape around the task at hand. An agent could combine operations from different applications with its own code and kernel services in a live program stream. The resulting interface, called an *Instant*, could evolve in place as the agent revises the stream to meet the user's changing needs.

![Agents combine application code and kernel services into live streams that share components and drive task-specific interfaces.](assets/task-views.png)

---

## Core Kernel Abstractions

- **Agents, Activities & Subscriptions:** Separates a long-lived *agent* identity from transient execution instances (*activities*). Idle agents page out context and environment state, leaving only identity and subscriptions in RAM; a kernel subscription index routes and coalesces events in microseconds. `agent.fork` shares immutable context prefixes so forked agents reuse the provider's prompt cache.
- **Live Program Streams:** Translates agent-generated assembly-level fragments into SFI-confined x86-64 native code chained through an edge table. Unfilled exits pause the activity in place (`code-missing` fault) until an agent appends the next fragment, and agents can hot-swap loops or insert probes at fragment boundaries while the stream is running.
- **Environments as On-Demand Kernels:** A unified `name → region | interface` binding table shared by native fragments and LLM tool calls. Missing names raise an `environment-missing` fault that pauses execution in place until an agent binds or implements the target. A ring-3 Linux compatibility layer projects the same binding table onto standard x86-64 ELF binaries (e.g., Python, shell tools).

---

## Repository Layout

| Path | Description |
| --- | --- |
| `base/` | Minimal `unsafe` hardware layer (UEFI loader, Multiboot, ACPI, interrupts, page tables, stack switching, SFI entry, stream assembler, PCI NVMe/AHCI, Intel `e1000e`/`igb`, and Virtio). |
| `iface/` | Interface-only crates defining core kernel data types and traits. |
| `components/` | Safe Rust kernel mechanisms (`event`, `activity`, `stream`, `env`, `context`, `model`, `linux`, `objects`, `objstore`, `drivers`, `net`, `netstack`, `tls`, `webgw`, `measure`). |
| `runtime/` | Agent runtime, kernel system API, and harness host. |
| `agents/` | Built-in system agents (scheduler, semantic matcher, context organizer, web gateway agents). |
| `kernel/` | Bare-metal x86-64 kernel entry point and module wiring. |
| `tools/` | Host tools for model forwarding and guest networking. |

---

## Quick Start

### Prerequisites

- **Build toolchain:** **Rust nightly** with `x86_64-unknown-none`, `rust-src`, and `llvm-tools-preview` (pinned in `rust-toolchain.toml`; `rustup` installs it automatically), GNU `binutils` (`as`, `ld`, `ar`, `objcopy`), and **Python 3.11+**.
- **Bare-metal UEFI deployment (no QEMU required):** `gdisk` (`sgdisk`), `dosfstools` (`mkfs.fat`), and `mtools` (`mmd`, `mcopy`) to build a bootable GPT/FAT32 USB image, plus an x86-64 UEFI/ACPI machine (with Secure Boot configured to allow unsigned EFI applications).

### Build the kernel

```bash
cargo build --locked --release -p agent-kernel --target x86_64-unknown-none
```

The resulting kernel ELF is `target/x86_64-unknown-none/release/agent-kernel`.

### Run the functional tests

Run `scripts/check.sh` on an x86-64 Linux host with KVM access, QEMU, OVMF (4 MiB firmware), Node.js, Python's `cryptography` package and the image-building tools listed above. The script builds the production kernel, runs host tests and boots disposable Multiboot and UEFI guests. Set `AGENT_OS_OVMF_DIR` for firmware installed outside `/usr/share/OVMF`.

### Deploy on Bare Metal (UEFI)

The kernel ELF boots directly on x86-64 hardware via UEFI (`EFI/BOOT/BOOTX64.EFI`) with ACPI discovery, NVMe/AHCI storage drivers, and Intel `e1000e`/`igb` Ethernet drivers.

```bash
# Package a bootable GPT/FAT32 UEFI image (builds the release kernel and EFI loader by default)
tools/build-uefi-image.py target/agentos-uefi.img

# Optional: include a KEY=VALUE boot.cfg (e.g., PHYSICAL_VOLUME=0) and boot files
# tools/build-uefi-image.py target/agentos-uefi.img --config boot.cfg --file NAME=PATH

# Flash to a verified USB device (WARNING: overwrites the entire target disk)
sudo dd if=target/agentos-uefi.img of=/dev/disk/by-id/<your-usb-device> bs=4M conv=fsync status=progress
```

Boot the target machine from the USB drive's x86-64 UEFI entry. Physical NVMe/AHCI disks can be bound explicitly in `boot.cfg` via `PHYSICAL_VOLUME` (primary writable block volume), `PHYSICAL_SCRATCH` (scratch disk), and `PHYSICAL_TOOLS` (read-only tool volume); all are optional when booting from an independent USB EFI system partition.

### Run your own program on an installed system

Place a statically linked x86-64 Linux ELF at `EFI/agent-os/files/program` on the EFI system partition and set `SCENARIO=run-program` in `EFI/agent-os/boot.cfg`. On boot, `AgentOS` runs the ELF inside its ring-3 Linux compatibility layer and prints the program's output and `run-program: exit=N` on the serial port.

For example, copy a static BusyBox binary as `program`, put text in `files/input.txt`, and save the following manifest as `files/launch.json` under `EFI/agent-os/`:

```json
{"argv":["busybox","cat","/message"],"env":["LANG=C"],"files":{"/message":"input.txt"}}
```

The keys of `files` are absolute paths inside the program's environment, and the values are filenames next to `launch.json` on the EFI partition. The optional manifest defaults to `argv=["/program"]`, an empty environment, and no input files. To prepare an image using an existing kernel:

```bash
printf 'SCENARIO=run-program\n' > boot.cfg
tools/build-uefi-image.py target/program.img --kernel target/x86_64-unknown-none/release/agent-kernel \
  --config boot.cfg --file program=/path/to/static-busybox \
  --file launch.json=launch.json --file input.txt=input.txt
```

A native `AgentOS` program stream uses the same installed entry. Save a UTF-8 stream-ISA fragment in `files/program` and put `{"kind":"stream","regions":{"numbers":"numbers.bin"}}` in `files/launch.json`. The loader binds the contents of `files/numbers.bin` as the named region `numbers`:

```asm
.entry main
main:
    mov r8,[numbers+0]
    add r8,2
    ret
```

The standalone stream entry runs a fragment ending in `ret` and prints return register `r8`. Boot with `SCENARIO=web-gateway` for interactive agents: the browser UI and WebSocket endpoint `/ws/v1` listen on port 8080. Set `MODEL_BASE_URL`, `MODEL_NAME`, and `MODEL_API_KEY` in `boot.cfg` (along with optional `TLS_CA_PEM` for custom root certificates) to enable model-backed agents.

---

## Implementation Scope

`AgentOS` is a standalone bare-metal x86-64 kernel written from scratch in Rust (using `no_std` libraries only for TCP/IP, TLS, and cryptography). It boots directly on x86-64 hardware via UEFI and ACPI, with native PCI drivers for NVMe, AHCI, and Intel `e1000e`/`igb` Ethernet alongside Virtio devices for QEMU/KVM. All `unsafe` code is isolated in `base/`. Crash-consistent persistence and multi-tenant security hardening are left for future work.
