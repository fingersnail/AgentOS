# Native build tools

The no_std library accepts shared protocol values through `invoke_native`.
Call `inputs_native(&request)` on the growing sparse view, then move the request
into `invoke_native(request, context)`. Discovery borrows file contents, visits
reachable literal Vim sources once per call and inspects Fortran imports and
-I search paths. The view can change between calls, so no graph or source
is cached across requests. Execution takes ownership of file buffers and
tracks the original presence of each touched path. Cancellation returns
status 130 with no writes or removals.

For a caller collecting execution evidence, `invoke_native_with_audit` takes
the same request and context plus a `&mut dyn FnMut(RecipeEvent)`. Make emits
`Enter(tool)` immediately before each selected recipe operation and
`Return(status)` immediately after it. These are synchronous children of
the calling make process. The events preserve ignored failures and silent
recipes. Unselected targets and dependency discovery produce no events.
The labels omit arguments and paths. A linked program is labelled
`executable`. An unsupported recipe reports `unavailable` with status 127.
An operation error reports 1 and cancellation of an operation reports 130.
The overall make status remains separate. The ordinary entry points do
not save or export a transcript.

The standalone JSON v1 adapters `inputs`, `invoke` and `invoke_with_cancel`
still parse one envelope per call. Build requires all seven request fields
and both file fields, ignores extensions, and distinguishes a malformed
envelope from an unsupported u16 version. Core's optional defaults do not
apply at this boundary. Build rejects a wire envelope over 3 MiB and checks
the remaining decoded input budget before allocating each byte buffer.
The native API checks the 1,024 argument limit directly. Legacy execution
historically removed argv before validating the workspace and retains that
behavior. For a sparse request use the native path throughout the loop.
Paths are owner-mode checked against supplied files and searchable directories.
There is no access to a host filesystem or host tools. Inputs and writes are
bounded to 1 MiB. An absent owner returns None. A recognized command reports
bad arguments, invalid input and missing operations as errors.

## Proofs

`coqc F.v` compiles the universal natural-number equality fragment to an
AgentOS proof object `F.vo`. For both direct and make invocations, discovery
includes the source and the object so an existing object's mode governs
replacement. `coqchk` needs only its object operand.
`coqchk F.vo` decodes the object and checks every
inference again without the source. The binary starts with `AgentOS.NatEq.vo`
and a version byte, then SHA-256 of the serialized theorem and rule records
and the records themselves. The hash detects damage. The kernel establishes
validity for closed True and False propositions and natural equalities by scope, type, definitional equality (recursion on the left argument
of addition), substitution, equality elimination and induction with a scoped
hypothesis. It also derives the supported Arith lemmas. A theorem becomes
available only after its derivation closes all goals. No admits or axioms.

This is a native object format. Upstream OCaml Coq cannot import it. Upstream
coqc can independently check the submitted source. No .glob, .aux, .vok or
.vos is emitted. There is no general CIC elaboration, plugin system, dependency
loader or full Ltac. Bounds include ASCII sources up to 32 KiB, 2,048 tokens,
24 binders, 64 theorems and unary naturals up to depth 112. See proof.rs for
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

## Ex and Vimscript

The vim and nvim names select an AgentOS batch editor. Version probes identify
the implementation. It accepts -N, -u NONE (including -Nu NONE), -i NONE, -n,
-es, -Es, -S, -c and -V with a numeric level and filename. It supports literal
whole-buffer substitutions, buffer writes, user commands, expression evaluation,
lists and dictionaries, functions and recursion, if/else, while, for, options,
sourcing, file output, tabs, window splits, layout queries and navigation.
Vi compatibility with -u NONE disables backslash continuation unless -N is
given. Errors remain visible even in batch mode. Logs, help and version banners
are native. The Ex buffer command accepts numeric IDs, the alternate
buffer (#) and literal name fragments. An abbreviation may touch its
argument, so a command like `:b.log` selects a matching filename. Exact,
prefix, suffix and substring matches have decreasing priority. Missing or
ambiguous matches report an error and preserve the current window.
Buffer pattern wildcards and forced replacement of modified buffers are
outside this subset.

Specific limits include a 64 KiB script, 64 windows, 24 function frames and
40 nested Ex blocks. Screen positions assume an 80 by 24 terminal with
approximate equal splits. Normal mode only accepts a line and column motion.
Regex editing, interactive UI, plugins requiring runtime files, arbitrary
options, general redirection, script-local namespace isolation across sourced
files, full error recovery and all option interactions are outside this subset.
Discovery and execution use the same batch options. The initial buffer,
the last verbose log, -S scripts and reachable literal sources are workspace
paths. An -S operand is a filename, including blanks and command separators.
Literal edit, write, redirection and writefile targets can also require
existing contents or permissions. Computed paths must already be present
in the supplied view.

## Verification

Use the package tests with an offline toolchain and the existing isolated
native-tools probe in a fresh private scratch directory. The latter accepts
--package build with --case recipe, --case compile-run, --case compile-error,
--case proof, --case proof-error and --case vim-edit. Verify core dispatch
separately for an integrated shell and sparse workspace. Neither mode needs
a host executable or a compatibility image in the guest.
