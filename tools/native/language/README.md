# Native Python command package

The `invoke` entry accepts a sparse v1 request as documented in ../core.
`invoke_with_cancel` also accepts a cancellation predicate. Each ordinary
script runs in a fresh interpreter. There is no guest executable, FFI,
subprocess or host callback for evaluation. All computation in this package
is safe Rust with no_std and alloc. No program stream is generated.

## Current scope

* python and python3 read a script, -c source, standard input or a workspace
  module (-m). The -B switch is accepted. Local source imports look up
  supplied files in the script directory, working directory and PYTHONPATH.
* The interpreter parses logical lines and evaluates expressions, calls,
  lexical functions, comprehensions, conditionals, loops, exception handlers,
  context-managed files and a subset of builtins. Integers are signed 64 bit.
  This is a Python subset. Unsupported syntax, imports or calls can fail, and
  some signatures, representation details and exceptional behavior differ
  from CPython. It does not generate Python bytecode.
* Native math and numpy subsets provide dense one- and two-dimensional f64
  arrays, scalar arithmetic, elementary functions, reductions, vector slice
  fills, Euclidean and vector infinity norms, square systems via pivoted
  elimination, and little-endian NPY output. There is no dependency on a
  Python installation. Unsupported shapes and operations such as lstsq
  return errors. Floating-point results can differ in the low bits.
* Allocation and step guards apply to each invocation. The adapter bounds
  request bytes at 4 MiB and combined decoded file input plus stdin at 2 MiB.
  Files total at most 2 MiB after writes. The outer workspace can impose a
  smaller limit. Owner permission bits govern input access and changes.
  Supply files referenced by a script as well as the script itself.
  A native slot uses an arena for cyclic references, reclaimed on exit.
  Logical allocation guards do not measure total allocator overhead.
* Native CSV, JSON, base64, calendar and frame operators include timestamp
  parsing, normalization, inner joins, filtering, nullable conversions,
  grouping, column mapping and record conversion. The flat Parquet reader
  accepts plain and dictionary V1 pages, uncompressed or raw Snappy. The
  writer emits uncompressed V1 columns with an explicit schema. Nested
  schemas, extension dtypes, full pandas indices, arbitrary formats and
  compression selection are unsupported.
* Unsupported packages and offline installation currently fail explicitly.
  This package does not yet provide the full standard library, full data libraries,
  general coroutine scheduler or a CPython-compatible interactive console.

The interpreter and operators are original implementations. Dependencies
include libm (MIT), base64 (MIT or Apache-2.0), serde and serde_json
(MIT or Apache-2.0). The differential tests use external CPython and NumPy
as references only.

## Independent validation

The isolated probe in tests/native-tools can load this package by path
without changing the root workspace. Use a fresh private output directory.
With the pinned toolchain and reference NumPy installed, run from the repo root

```sh
python3 -B tests/native-tools/probe.py --package language --out "$OUT" --build-only
TMPDIR="$OUT/tmp" PYTHONPATH=tests/native-tools python3 -B tools/native/language/tests/differential.py "$OUT/probe.elf"
```

Each probe boots a fresh single-CPU QEMU guest under the shared lease. It
compares actual output, status and workspace deltas. Failure cases compare
the exception class, not a complete CPython traceback. These checks exercise
the package ABI independently of the shell and worker.

For table cases run tests/tables.py from this package using the same command
line and a reference environment with pandas and PyArrow as well as NumPy.
The test reads output with an independent Parquet reader. It compares values,
field order, types and nullability. Encodings need not be byte-identical.
