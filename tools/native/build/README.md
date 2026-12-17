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
