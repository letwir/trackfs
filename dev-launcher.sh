#!/bin/sh
set -eu

export FUSE_LIBRARY_PATH="${FUSE_LIBRARY_PATH:-/usr/lib/libfuse.so.2}"
export PYTHONPYCACHEPREFIX=/tmp/__pycache__

if [ -f /work/.pypirc ]; then
    ln -sf /work/.pypirc "$HOME/.pypirc"
fi

if [ ! -x /work/.venv/bin/python ]; then
    python -m venv /work/.venv
fi
export VIRTUAL_ENV=/work/.venv
export PATH="/work/.venv/bin:${PATH}"
/work/.venv/bin/python -m pip install -e '/work[dev]'

export ENV=/work/tools.sh
exec /bin/sh "$@"
