"""Prints what dbt asks a Python interpreter about itself, as one line of JSON.

dbt runs this with the names of the packages it needs as arguments. A package that
cannot be imported has no version.
"""

import importlib
import json
import sys
from importlib import metadata


def version(name):
    try:
        module = importlib.import_module(name)
    except ImportError:
        return None
    found = getattr(module, "__version__", None)
    if found is None:
        try:
            found = metadata.version(name)
        except metadata.PackageNotFoundError:
            return None
    return str(found)


print(
    json.dumps(
        {
            "executable": sys.executable,
            "python": list(sys.version_info[:3]),
            "packages": {name: version(name) for name in sys.argv[1:]},
        }
    )
)
