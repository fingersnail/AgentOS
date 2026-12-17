# Native build tools

The no_std library accepts JSON v1 through `invoke` and `invoke_with_cancel`.
Paths are owner-mode checked against supplied files and searchable directories.
There is no access to a host filesystem or host tools. Inputs and writes are
bounded to 1 MiB. An absent owner returns None. A recognized command reports
bad arguments, invalid input and missing operations as errors.

## Proofs

`coqc F.v` compiles the universal natural-number equality fragment to an
AgentOS proof object `F.vo`. `coqchk F.vo` decodes the object and checks every
inference again without the source. The binary starts with `AgentOS.NatEq.vo`
and a version byte, then SHA-256 of the serialized theorem and rule records
and the records themselves. The hash detects damage. The kernel establishes
validity by scope, type, definitional equality (recursion on the left argument
of addition), substitution, equality elimination and induction with a scoped
hypothesis. It also derives the supported Arith lemmas. A theorem becomes
available only after its derivation closes all goals. No admits or axioms.

This is a native object format. Upstream OCaml Coq cannot import it. Upstream
coqc can independently check the submitted source. No .glob, .aux, .vok or
.vos is emitted. There is no general CIC elaboration, plugin system, dependency
loader or full Ltac. Bounds include ASCII sources up to 32 KiB, 2,048 tokens,
24 binders, 64 theorems and unary naturals up to depth 96. See proof.rs for
the syntax and exact limits.

## Compilation and execution

* `make` reads GNUmakefile, makefile or Makefile, or an explicit -f. It
  expands recursive, immediate, conditional and appended variables, command
  line overrides, automatic variables, explicit rules and .PHONY. It checks
  prerequisite order, missing rules, cycles and recipe failures. Supported
  recipes are echo, true, false, :, rm (-f and extension patterns), gfortran,
  coqc and linked local Fortran binaries. There is no implicit shell fallback.
  Without v1 timestamps, dependency-bearing targets are always rebuilt once.
* `gfortran` reads free-form .f90, checks declarations, array indices,
  procedure parameters and imported module interfaces. -I searches modules,
  -c emits typed relocatable objects and module interfaces, -O2 folds numeric
  constants, -o links a main program and matching modules. -fopenmp enables
  parallel DO with static scheduling and a private scalar addition reduction.
  OMP_NUM_THREADS selects 1 to 64 logical lanes (default 1). Execution is
  serialized, without parallel speedup or a full OpenMP runtime.
* Native program objects contain the linked typed instructions, no source or
  saved outputs. Execution checks mode, object hash and IR types, then runs
  with fresh input and workspace handles. The VM supports integer, real and
  fixed character scalars, one-dimensional arrays, allocation, arithmetic,
  DO, module subroutines with intent, stdin, file output and limited I/F/A
  formats. Native .o/.mod and executables cannot be linked by GCC or run as
  Linux programs. There is no general Fortran frontend, GNU ld, implicit make
  rules, full shell grammar or full list-directed formatting.

For sparse dispatch, call `inputs` with a partial v1 request, add existing
readable files it names and repeat until stable. Expand extension patterns
only in the containing directory. Pass the executable itself for a path
command after checking `is_executable`. `owns` identifies tool names.
