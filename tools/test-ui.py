"""Run each frontend regression in its own Node process from the repository root."""
import argparse
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
BROWSER_TESTS = {'test_console_ui.cjs', 'test_storage_ui.cjs'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--group', choices=('all', 'fast', 'browser'), default='all',
                        help='Use fast when Chrome is unavailable; CI runs all groups.')
    args = parser.parse_args()
    tests = sorted((ROOT / 'tests').glob('test_*.cjs'),
                   key=lambda test: (test.name in BROWSER_TESTS, test.name))
    if args.group != 'all':
        tests = [test for test in tests
                 if (test.name in BROWSER_TESTS) == (args.group == 'browser')]
    if not tests:
        parser.error('No frontend regressions were found.')
    for test in tests:
        print(f'验证 {test.relative_to(ROOT)}', flush=True)
        result = subprocess.run(['node', str(test)], cwd=ROOT)
        if result.returncode:
            return result.returncode
    print(f'通过 {len(tests)} 个前端回归文件。', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
