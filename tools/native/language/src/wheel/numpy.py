"""Native arrays backed by the language runtime's bounded numerical kernels."""
from _wagent_numpy import array, asarray, copy, dot, empty, exp, eye, isfinite
from _wagent_numpy import float64, int64, inf, linalg, load, log, max, maximum, mean, min
from _wagent_numpy import ndarray, ogrid, ones, ones_like, reshape, save, savetxt
from _wagent_numpy import sqrt, sum, unique, zeros, zeros_like, argsort

__version__ = "0.1.0+wagent.1"


def arange(start, stop=None, step=1):
    """Build an array from an integer range using the normal sequence limits."""
    if stop is None:
        stop = start
        start = 0
    return array(list(range(start, stop, step)))
