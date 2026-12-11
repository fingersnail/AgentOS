"""Read per-CPU histograms and futex counts from the benchmark guest's tracepoint links."""

import contextlib
import ctypes as C
import math
import os


class Trace:
    def __init__(self, path):
        self.resources = contextlib.ExitStack()
        lib = self.lib = C.CDLL("libbpf.so.1", use_errno=True)
        ptr = C.c_void_p
        for name, result, args in [
            ("bpf_object__open_file", ptr, [C.c_char_p, ptr]),
            ("bpf_object__load", C.c_int, [ptr]),
            ("bpf_object__next_program", ptr, [ptr, ptr]),
            ("bpf_program__attach", ptr, [ptr]),
            ("bpf_link__destroy", C.c_int, [ptr]),
            ("bpf_object__close", None, [ptr]),
            ("bpf_object__find_map_fd_by_name", C.c_int, [ptr, C.c_char_p]),
            ("bpf_map_lookup_elem", C.c_int, [C.c_int, ptr, ptr]),
        ]:
            fn = getattr(lib, name)
            fn.restype, fn.argtypes = result, args
        try:
            obj = lib.bpf_object__open_file(os.fsencode(path), None)
            if not obj:
                raise OSError(C.get_errno(), "open trace object")
            self.resources.callback(lib.bpf_object__close, obj)
            if lib.bpf_object__load(obj):
                raise OSError(C.get_errno(), "load tracepoints")
            self.fd = lib.bpf_object__find_map_fd_by_name(obj, b"counts")
            cpus = lib.libbpf_num_possible_cpus()
            if self.fd < 0 or cpus <= 0:
                raise RuntimeError("missing trace counter map")
            self.values = ((C.c_uint64 * 36) * cpus)()
            prog = None
            while prog := lib.bpf_object__next_program(obj, prog):
                link = lib.bpf_program__attach(prog)
                if not link:
                    raise OSError(C.get_errno(), "attach guest tracepoint")
                self.resources.callback(lib.bpf_link__destroy, link)
        except BaseException:
            self.resources.close()
            raise

    def sample(self):
        if self.lib.bpf_map_lookup_elem(self.fd, C.byref(C.c_uint32(0)), C.byref(self.values)):
            raise OSError(C.get_errno(), "read trace counters")
        return list(map(sum, zip(*self.values)))

    def close(self):
        self.resources.close()


def difference(first, last):
    counts = [b - a for a, b in zip(first, last)]
    bins = counts[:32]
    wakes = sum(bins)

    def upper(q):
        rank = math.ceil(wakes * q)
        for index, n in enumerate(bins):
            rank -= n
            if rank <= 0:
                return (2 << index) * 1000 if wakes else None

    return dict(
        wake_samples=wakes,
        wake_mean_ns=counts[32] // wakes if wakes else None,
        wake_p50_upper_ns=upper(0.50),
        wake_p99_upper_ns=upper(0.99),
        wake_histogram=bins,
        migrations=counts[33],
        futex_wakes=counts[34],
        empty_wakes=counts[35],
    )
