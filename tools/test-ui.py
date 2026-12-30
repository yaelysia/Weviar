"""Run each frontend regression in its own Node process from the repository root."""
import argparse
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
BROWSER_TESTS = {'test_console_ui.cjs', 'test_storage_ui.cjs', 'test_session_loading.cjs'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--group', choices=('all', 'fast', 'browser'), default='all',
                        help='Use fast when Chrome is unavailable; CI runs all groups.')
    args = parser.parse_args()
    tests = sorted((ROOT / 'tests').glob('test_*.cjs'))
    count = 0
    for group, jobs in (('fast', 2), ('browser', 1)):
        if args.group not in ('all', group):
            continue
        files = [test for test in tests if (test.name in BROWSER_TESTS) == (group == 'browser')]
        if files:
            result = subprocess.run(['node', '--test', f'--test-concurrency={jobs}', *files], cwd=ROOT)
            if result.returncode:
                return result.returncode
            count += len(files)
    if not count:
        parser.error('No frontend regressions were found.')
    print(f'通过 {count} 个前端回归文件。', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
