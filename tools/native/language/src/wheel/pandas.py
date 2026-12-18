"""Native tables for the workspace Python runtime."""
import numpy as _np
from _wagent_pandas import DataFrame, concat, isna, notna, read_csv, read_json
from _wagent_pandas import read_parquet, to_datetime, to_numeric

__version__ = "0.1.0+wagent.1"

if _np.__version__ != "0.1.0+wagent.1":
    raise ImportError("pandas requires numpy==0.1.0+wagent.1")


def merge(left, right, how="inner", on=None):
    """Combine two frames on their matching columns."""
    return left.merge(right, how=how, on=on)
