"""Install the optional Claude history reader for the executing account only."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import urllib.request
import zipfile

import native_features
from wevia_platform import BACKGROUND

# The embedded node runtime has neither pip nor ensurepip. Use a verified,
# temporary installer, never install it in the runtime or the user's Python.
PIP_WHEEL = ('https://files.pythonhosted.org/packages/44/3c/d717024885424591d5376220b5e836c2d5293ce2011523c9de23ff7bf068/'
             'pip-25.3-py3-none-any.whl')
PIP_DIGEST = '9655943313a94722b7774661c21049070f6bbb0a1516bf02f7c8d5d9201514cd'
PACKAGE = 'claude-agent-sdk==0.2.199'


def probe():
    try:
        sdk = native_features.sdk()
    except (ImportError, OSError):
        return {'ready': False, 'installable': not os.path.lexists(native_features.SDK_DIRECTORY)
                and sys.version_info >= (3, 10)}
    return {'ready': True, 'version': getattr(sdk, '__version__', ''), 'installable': False}


def download(stage):
    with urllib.request.urlopen(PIP_WHEEL, timeout=45) as response:
        data = response.read(4 << 20)
    if hashlib.sha256(data).hexdigest() != PIP_DIGEST:
        raise ValueError('pip 安装器校验失败')
    wheel = stage.parent / 'pip.whl'
    wheel.write_bytes(data)
    bootstrap = stage.parent / 'bootstrap'
    with zipfile.ZipFile(wheel) as archive:
        archive.extractall(bootstrap)
    subprocess.run([sys.executable, '-I', '-B', '-c',
                    'import runpy,sys;sys.path.insert(0,sys.argv.pop(1));runpy.run_module("pip",run_name="__main__")',
                    str(bootstrap), '--isolated', '--disable-pip-version-check', '--no-cache-dir',
                    'install', '--no-input', '--no-compile', '--only-binary=:all:', '--index-url',
                    'https://pypi.org/simple', '--target', str(stage), PACKAGE],
                   cwd=stage.parent, check=True, timeout=500, **BACKGROUND)
    # This component reads history only. The user's CLI stays in charge of turns.
    for relative in ('claude_agent_sdk/_bundled', 'Scripts', 'bin'):
        path = stage / relative
        if path.is_dir():
            shutil.rmtree(path)


def install():
    state = probe()
    if state['ready']:
        return
    if not state['installable']:
        raise ValueError('已有 SDK 目录或 Python 版本不兼容，未覆盖原文件')
    target = Path(native_features.SDK_DIRECTORY)
    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target.parent, prefix='.weviar-sdk-') as tmp:
        stage = Path(tmp) / 'sdk'
        download(stage)
        # Validate in a clean interpreter, independent of any failed imports.
        subprocess.run([sys.executable, '-B', '-X', 'utf8', str(Path(__file__).resolve()), 'verify', str(stage)],
                       check=True, timeout=30, **BACKGROUND)
        if os.path.lexists(target):
            raise FileExistsError('SDK 目录已经变更')
        stage.rename(target)


if __name__ == '__main__':
    if sys.argv[1:] == ['probe']:
        print(json.dumps(probe()))
    elif sys.argv[1:] == ['install']:
        install()
    elif len(sys.argv) == 3 and sys.argv[1] == 'verify':
        native_features.SDK_DIRECTORY = sys.argv[2]
        api = native_features.sdk()
        if not Path(api.__file__).resolve().is_relative_to(Path(sys.argv[2]).resolve()):
            raise ImportError('未加载新下载的 SDK')
        with tempfile.TemporaryDirectory() as empty:
            list(api.list_sessions(directory=empty, include_worktrees=False))
    else:
        raise SystemExit('Expected probe or install')
