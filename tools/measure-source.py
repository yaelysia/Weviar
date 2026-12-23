"""Measure first-party source at a commit, without checking it out (Pygments 2.19.2)."""
import argparse
from collections import Counter
from io import BytesIO
from pathlib import PurePosixPath
import subprocess
from zipfile import ZipFile

from pygments.lexers import get_lexer_for_filename
from pygments.token import Comment, String


def group(path):
    if path.parts[0] == 'vendor' or path.suffix in ('', '.md', '.lock'):
        return None
    if ('tests' in path.parts or path.name == 'tests.rs' or path.name.endswith('_tests.rs')
            or 'debug' in path.parts
            or path.match('tools/test-*') or path.match('tools/inference/check*.py')):
        return 'tests'
    if path.suffix in ('.toml', '.xml', '.properties', '.json', '.yml'):
        return 'definitions'
    if ('examples' in path.parts or 'docs' in path.parts
            or path.parts[0] == 'tools' and path.suffix != '.rs'
            or path.name.startswith('build-') or path.suffix == '.gradle' or path.name == 'build.rs'):
        return 'tooling'
    return 'runtime'


def measure(path, text):
    pieces = []
    for kind, value in get_lexer_for_filename(path.name).get_tokens(text):
        if kind in String.Doc or (kind in Comment and kind not in Comment.Preproc):
            value = '\n' * value.count('\n')
        pieces.append(value)
    lengths = [len(''.join(line.split())) for line in ''.join(pieces).split('\n')]
    return sum(map(bool, lengths)), sum(lengths)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('revision', nargs='?', default='HEAD')
    parser.add_argument('--files', action='store_true')
    args = parser.parse_args()
    archive = subprocess.check_output(['git', 'archive', '--format=zip', args.revision])
    totals = Counter()
    with ZipFile(BytesIO(archive)) as files:
        for name in files.namelist():
            path = PurePosixPath(name)
            if name.endswith('/') or not (section := group(path)):
                continue
            lines, chars = measure(path, files.read(name).decode('utf-8-sig'))
            if args.files:
                print(section, lines, chars, name, sep='\t')
            for key in (section, 'total'):
                totals[key, 'files'] += 1
                totals[key, 'lines'] += lines
                totals[key, 'chars'] += chars
    for key in ('runtime', 'tests', 'tooling', 'definitions', 'total'):
        print(key, *(totals[key, unit] for unit in ('lines', 'chars', 'files')), sep='\t')


if __name__ == '__main__':
    main()
