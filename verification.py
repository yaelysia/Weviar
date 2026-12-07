"""Execution settings for validation jobs persisted by earlier workbench releases."""
import hashlib
import configparser
import os
from pathlib import Path
import sys
import shlex

import bridge


def default_python(workspace):
    return '.venv/bin/python' if (Path(workspace) / '.venv/bin/python').is_file() else sys.executable


def default_environment(workspace):
    parser = configparser.ConfigParser(interpolation=None)
    try:
        parser.read(Path(workspace) / 'pytest.ini')
        paths = shlex.split(parser.get('pytest', 'pythonpath', fallback=''))
    except (configparser.Error, ValueError):
        paths = []
    return {'PYTHONPATH': os.pathsep.join(p if Path(p).is_absolute() else '{project}/' + p for p in paths)} if paths else {}


def python_executable(config):
    path = Path(config['validation_python']).expanduser()
    if not path.is_absolute():
        path = Path(config['workspace']) / path
    # Do not resolve a venv's symlink to the system interpreter: that loses the venv.
    if not path.is_file() or not os.access(path, os.X_OK):
        raise ValueError('现有验证 Python 解释器不可用：' + str(path))
    return str(path.absolute())


def stored_check(config, request):
    """Fill execution defaults for existing records, including the original name/argv format."""
    if not isinstance(request, dict):
        raise ValueError('已保存的验证任务格式无效')
    argv = request.get('argv')
    if not isinstance(argv, list) or not argv or not argv[0] or any(not isinstance(a, str) or '\0' in a for a in argv):
        raise ValueError('argv 必须是非空参数数组；需要 shell 时显式使用 ["bash", "-lc", "命令"]')
    name = request.get('name', '自定义验证')
    if not isinstance(name, str) or not name.strip():
        raise ValueError('验证名称不能为空')
    cwd = request.get('cwd', '.')
    if not isinstance(cwd, str):
        raise ValueError('cwd 必须是快照中的相对目录')
    cwd = '.' if cwd == '.' else bridge.safe_relative(cwd)
    worktree = request.get('worktree')
    if worktree is not None and (not isinstance(worktree, str) or not worktree.strip() or '\0' in worktree):
        raise ValueError('worktree 必须是云端 Git 工作树路径')
    env = request.get('env', {})
    if not isinstance(env, dict) or any(not isinstance(k, str) or not k or '=' in k or '\0' in k
            or not isinstance(v, str) or '\0' in v for k, v in env.items()):
        raise ValueError('env 必须是环境变量名到文本值的映射')
    stdin = request.get('stdin')
    if stdin is not None and (not isinstance(stdin, str) or '\0' in stdin):
        raise ValueError('stdin 必须是脚本文本')
    timeout = request.get('timeout_seconds', config['test_timeout_seconds'])
    if type(timeout) is not int or timeout < 1:
        raise ValueError('timeout_seconds 必须是正整数')
    return {**request, 'name': name.strip(), 'argv': list(argv), 'cwd': cwd,
            'env': dict(env), 'stdin': stdin, 'timeout_seconds': timeout}


def prepare(config, check, snapshot, run_dir, remote_project):
    snapshot = snapshot.absolute()
    cwd = (snapshot / check['cwd']).resolve()
    if not cwd.is_dir() or not cwd.is_relative_to(snapshot.resolve()):
        raise ValueError('cwd 不存在或不在本次快照中：' + check['cwd'])
    python = python_executable(config)
    references = {str(bridge.reference_path(source).absolute()): str(snapshot / target)
                  for target, source in config['reference_files'].items()}

    def expand(value):
        value = value.replace('{python}', python).replace('{project}', str(snapshot)).replace('{bridge}', str(Path(__file__).resolve().parent))
        for source, target in references.items():
            if value == source or value.startswith(source + '::'):
                return target + value[len(source):]
        for source in (config['workspace'], remote_project):
            source = str(source).rstrip('/')
            if value == source:
                value = str(snapshot)
            else:
                value = value.replace(source + '/', str(snapshot) + '/')
        return value

    argv = [expand(a) for a in check['argv']]
    if check['argv'][0] in ('{python}', 'python', 'python3', '.venv/bin/python', config['validation_python'], python):
        argv[0] = python
    elif '/' in argv[0] and not Path(argv[0]).is_absolute():
        argv[0] = str(cwd / argv[0])
    env = os.environ.copy()
    venv = Path(python).parent.parent
    if (venv / 'pyvenv.cfg').is_file():
        env.update(VIRTUAL_ENV=str(venv), PATH=str(Path(python).parent) + os.pathsep + env.get('PATH', ''))
    if env.get('PYTHONPATH'):
        env['PYTHONPATH'] = expand(env['PYTHONPATH'])
    overrides = {**config.get('validation_env', {}), **check['env']}
    env.update(WORKBENCH_SNAPSHOT_ROOT=str(snapshot), WORKBENCH_JOB_ID=run_dir.name, PWD=str(cwd))
    env.update({key: expand(value) for key, value in overrides.items()})
    stdin_path = None
    digest = None
    if check['stdin'] is not None:
        stdin_path = run_dir / 'stdin.txt'
        stdin_path.write_bytes(check['stdin'].encode('utf-8'))
        digest = hashlib.sha256(stdin_path.read_bytes()).hexdigest()
    detail = {'argv': argv, 'cwd': str(cwd), 'env': {k: env[k] for k in overrides},
              'python': python, 'timeout_seconds': check['timeout_seconds'], 'stdin_sha256': digest,
              'stdin_bytes': stdin_path.stat().st_size if stdin_path else 0}
    bridge.save(run_dir / 'execution.json', detail)
    return argv, cwd, env, stdin_path, detail
