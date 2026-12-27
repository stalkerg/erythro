#!/bin/sh
# Example: ERYTHRO_LINKER_LOG=$PWD/links.jsonl RUSTFLAGS="-C linker=$PWD/linker_timer_wrapper.sh" cargo test
# ts is the start in CLOCK_MONOTONIC nanoseconds, shared with exp_a_cargo.py.
# Keep stdin and both output streams intact, including for failed links.
if [ -n "${ERYTHRO_FUSE_LD:-}" ]; then
    set -- "$@" "-fuse-ld=$ERYTHRO_FUSE_LD"
fi
if [ -z "${ERYTHRO_LINKER_LOG:-}" ]; then
    exec "${ERYTHRO_REAL_LINKER:-cc}" "$@"
fi

exec python3 -IS -c '
import os, sys, time

args = sys.argv[1:]
cc = os.environ.get("ERYTHRO_REAL_LINKER") or "cc"
start = time.monotonic_ns()
try:
    pid = os.posix_spawnp(cc, [cc, *args], os.environ)
    status = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
except FileNotFoundError:
    status = 127
except OSError:
    status = 126
elapsed = time.monotonic_ns() - start
if status < 0:
    status = 128 - status

import json
output = None
for i, arg in enumerate(args):
    if arg in ("-o", "--output") and i + 1 < len(args):
        output = args[i + 1]
    elif arg.startswith("--output="):
        output = arg[9:]
    elif arg.startswith("-o") and len(arg) > 2:
        output = arg[2:]

record = dict(ts=start, duration_ms=elapsed / 1e6, output=output,
              exit_code=status, cmd_argc=len(args))
# A single append syscall per record: parallel rustc processes share this log.
fd = os.open(os.environ["ERYTHRO_LINKER_LOG"], os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
os.write(fd, (json.dumps(record) + "\n").encode())
os.close(fd)
sys.exit(status)
' "$@"
