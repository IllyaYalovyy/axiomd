#!/usr/bin/env python3
"""Run the authoritative gate with complete CI coverage and retained diagnostics."""
import os
from pathlib import Path
import subprocess
import sys


def main():
    if sys.argv[1:] != ['test']:
        raise SystemExit('usage: scripts/ci.py test (from the repository root)')
    output = Path('out/ci')
    output.mkdir(parents=True, exist_ok=True)
    skipped = False
    completed = False
    environment = {**os.environ, 'AXIOMD_PERF_SOAK': '1', 'RUST_TEST_THREADS': '1'}
    with (output / 'quality.log').open('w') as log:
        with subprocess.Popen(
            ['./scripts/quality.sh'], env=environment,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, errors='replace',
        ) as process:
            for line in process.stdout:
                print(line, end='', flush=True)
                log.write(line)
                log.flush()
                skipped |= any(marker in line for marker in
                               ('NOT CHECKED', 'NOT MEASURED', 'Skipping Rust checks',
                                'Skipping Node checks', 'Skipping Python checks'))
                completed |= line.strip() == '==> Quality gate passed'
            status = process.wait()
    if status or skipped or not completed:
        raise SystemExit(
            f'CI gate failed: exit={status}, skipped={skipped}, completed={completed}. '
            'See out/ci/quality.log; artifacts must not be published.'
        )


if __name__ == '__main__':
    main()
