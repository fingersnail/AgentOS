# Native GraphiteSQL port

The source is the Rust library from the public graphitesql 0.2.0 crate
(SPDX blessing). See LICENSE, NOTICE and ATTRIBUTION.md. The package omits
the CLI, C and WebAssembly bindings, examples and external test fixtures.
The native build uses core and alloc. No build script or FFI is involved.

The upstream no_std guard retains one process-wide high-water address.
Two worker stacks separated by 2 MiB can trip its 1.5 MiB release limit
even when the second query is shallow. Serializing calls still retains the
address of the previous stack.

The parser and code generator now each hold a private stack budget. The
generator stores it in VarList, which accompanies expression conversion and
name resolution. Every recursive check reads the budget for the active
parse. The address of a local is used only to compare distances during that
pass. No pointer is dereferenced. Freestanding builds use a smaller budget
to leave room for the shell, caller and intermediate frames. A release
carrier has 64 KiB. The recursive passes check a 34 KiB delta, leaving
30 KiB for entry frames and the work between checks. This check cannot
reserve space for an arbitrary caller. Nested SELECT parsing keeps results
boxed through the recursion, and compound code generation links boxes
directly instead of copying intermediate arms on the stack.

The changes are in src/lib.rs, src/util/stack.rs, src/connection/mod.rs,
src/sql/parser.rs and src/vm/codegen/{tree,expr,resolve,select,subquery}.rs.
The remaining library modules come from the upstream release.
