"""Run one Codex CLI task for a registered local project, using stdin as the prompt."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parent
POWERSHELL = '/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe'
FIND_WINDOWS_CODEX = r"""
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$cli = Get-Command codex.exe -CommandType Application -ErrorAction SilentlyContinue
if ($cli) { $cli.Source; exit }
$app = Get-AppxPackage -Name OpenAI.Codex | Select-Object -First 1
if ($app) { Join-Path $app.InstallLocation 'app\resources\codex.exe' }
"""


def project_path(project_id, registry_path=ROOT / '.state/projects.json'):
    registry = json.loads(registry_path.read_text(encoding='utf-8-sig'))
    project = next((row for row in registry['projects'] if row['id'] == project_id), None)
    if project is None:
        raise ValueError('找不到已登记的项目 ID：' + project_id)
    workspace = Path(project['workspace'])
    if not workspace.is_absolute() or not workspace.is_dir():
        raise ValueError('本机项目目录不可用：' + str(workspace))
    return workspace.resolve()


def codex_launch(workspace):
    env = os.environ.copy()
    override = env.get('WORKBENCH_CODEX')
    if override:
        native = shutil.which(override)
        if not native:
            raise ValueError('WORKBENCH_CODEX 指定的 CLI 不可执行')
        return native, cli_path(native, workspace), env
    native = shutil.which('codex') or shutil.which(str(Path.home() / '.local/bin/codex'))
    if native:
        return native, str(workspace), env

    if os.name == 'nt':
        powershell = Path(env['WINDIR']) / 'System32/WindowsPowerShell/v1.0/powershell.exe'
        installed = subprocess.check_output([str(powershell), '-NoProfile', '-NonInteractive', '-Command',
                                             FIND_WINDOWS_CODEX], encoding='utf-8', timeout=10).strip()
        if installed and Path(installed).is_file():
            return installed, str(workspace), env
        raise ValueError('当前 Windows 账户没有可执行的 Codex CLI。')

    # SSH commands often skip the .bashrc block that activates NVM.
    nvm_dir = Path(env.get('NVM_DIR') or Path.home() / '.nvm')
    if (nvm_dir / 'nvm.sh').is_file():
        try:
            node = subprocess.check_output(
                ['bash', '--noprofile', '--norc', '-c',
                 '. "$NVM_DIR/nvm.sh" --no-use && nvm which default'],
                env={**env, 'NVM_DIR': str(nvm_dir)}, text=True, stderr=subprocess.DEVNULL, timeout=8,
            ).strip()
        except (OSError, subprocess.SubprocessError):
            node = ''
        if Path(node).is_absolute() and shutil.which(node):
            node_bin = Path(node).parent
            native = shutil.which(str(node_bin / 'codex'))
            if native:
                env['PATH'] = str(node_bin) + os.pathsep + env.get('PATH', os.defpath)
                return native, str(workspace), env

    cli = shutil.which('codex.exe')
    if cli is None and Path(POWERSHELL).is_file():
        windows_path = subprocess.check_output(
            [POWERSHELL, '-NoProfile', '-NonInteractive', '-Command', FIND_WINDOWS_CODEX],
            cwd=ROOT, encoding='utf-8', timeout=10,
        ).strip()
        if windows_path:
            cli = subprocess.check_output(
                ['wslpath', '-u', windows_path], encoding='utf-8', timeout=5,
            ).strip()
    if not cli or not Path(cli).is_file():
        raise ValueError('找不到 Codex CLI。请检查本机 WSL 的 codex 或已安装的 Windows Codex。')
    windows_workspace = subprocess.check_output(
        ['wslpath', '-w', str(workspace)], encoding='utf-8', timeout=5,
    ).strip()
    return cli, windows_workspace, env


def verify_head(workspace, expected):
    if not re.fullmatch(r'[0-9a-fA-F]{7,64}', expected):
        raise ValueError('需要完整提交哈希或至少 7 位的十六进制前缀')
    head = subprocess.check_output(
        ['git', '--no-optional-locks', '-C', str(workspace), 'rev-parse', '--verify', 'HEAD'],
        text=True, timeout=8,
    ).strip()
    if not head.startswith(expected.lower()):
        raise ValueError(f'本机 HEAD 为 {head}，与指定版本 {expected} 不一致')


def worktree_path(workspace, value):
    if value is None:
        return workspace
    if not isinstance(value, str) or not value.strip() or '\0' in value:
        raise ValueError('worktree 必须是本机 Git 工作树路径')
    candidate = (workspace / value).resolve()
    if candidate == workspace:
        return workspace

    def git_path(repo, *args):
        output = subprocess.check_output(['git', '-C', str(repo), 'rev-parse', *args],
                                         stderr=subprocess.DEVNULL, timeout=8)
        line = output.removesuffix(b'\n')
        if os.name == 'nt':
            line = line.removesuffix(b'\r')
        return Path(os.fsdecode(line)).resolve()

    common_args = ('--path-format=absolute', '--git-common-dir')
    try:
        common = git_path(workspace, *common_args)
        if git_path(candidate, '--show-toplevel') == candidate and git_path(candidate, *common_args) == common:
            git_dir = git_path(candidate, '--absolute-git-dir')
            marker = candidate / '.git'
            if git_dir == common == marker:
                return candidate
            if git_dir.parent == common / 'worktrees':
                # Git links the registration back to the checkout's .git file.
                backlink = os.fsdecode((git_dir / 'gitdir').read_bytes().rstrip(b'\r\n'))
                if (git_dir / backlink).resolve() == marker:
                    return candidate
    except (OSError, subprocess.SubprocessError):
        pass
    raise ValueError('worktree 必须是当前项目已登记的本机 Git 工作树根目录')


def workspace_path(workspace, value, *, file=False):
    if not isinstance(value, str) or not value.strip() or '\0' in value:
        raise ValueError('工作目录或文件路径无效')
    path = (workspace / value).resolve()
    if not path.is_relative_to(workspace) or not (path.is_file() if file else path.is_dir()):
        raise ValueError('工作目录和输入文件必须位于所选工作树内：' + value)
    return path


def cli_path(cli, path):
    if os.name != 'nt' and Path(cli).suffix.lower() == '.exe':
        return subprocess.check_output(['wslpath', '-w', str(path)], encoding='utf-8', timeout=5).strip()
    return str(path)


def task_command(workspace, *, write=False, json_events=False, model=None, reasoning_effort=None,
                 web_search=None, ephemeral=False, skip_git_repo_check=False, images=(), response_schema=None,
                 last_message=None, subcommand=(), use_prompt=True):
    cli, cwd, env = codex_launch(workspace)
    sandbox = 'workspace-write' if write else 'read-only'
    command = [cli, 'exec', '--cd', cwd, '--sandbox', sandbox, '--color', 'never']
    if model is not None:
        command.append('--model=' + model)
    for key, value in (('model_reasoning_effort', reasoning_effort), ('web_search', web_search)):
        if value is not None:
            command.extend(['-c', key + '=' + json.dumps(value, ensure_ascii=False)])
    if ephemeral:
        command.append('--ephemeral')
    if skip_git_repo_check:
        command.append('--skip-git-repo-check')

    for path in images:
        command.append('--image=' + cli_path(cli, path))
    if response_schema is not None:
        command.extend(['--output-schema', cli_path(cli, response_schema)])
    if last_message is not None:
        command.extend(['--output-last-message', cli_path(cli, last_message)])
    if json_events:
        command.append('--json')
    command.extend(subcommand)
    if use_prompt:
        command.append('-')
    return command, env


def main():
    parser = argparse.ArgumentParser(description='从标准输入读取任务，在协作台已登记的本机项目中运行 Codex。')
    parser.add_argument('project', help='协作台项目 ID，例如 project-id')
    parser.add_argument('--check', action='store_true', help='检查目录、CLI 和登录状态')
    parser.add_argument('--write', action='store_true', help='使用 Codex 的 workspace-write 模式，默认只读')
    parser.add_argument('--json', action='store_true', help='输出 Codex JSONL 事件')
    parser.add_argument('--expect-head', help='要求本机 HEAD 匹配此提交哈希或至少 7 位的前缀')
    parser.add_argument('--model', help='覆盖本次执行的 Codex 模型')
    parser.add_argument('--reasoning-effort', help='覆盖本次执行的思考强度')
    parser.add_argument('--worktree', help='使用当前项目已登记的本机 Git 工作树')
    args = parser.parse_args()
    try:
        workspace = worktree_path(project_path(args.project), args.worktree)
        if args.expect_head:
            verify_head(workspace, args.expect_head)
        if args.check:
            cli, cwd, env = codex_launch(workspace)
            print(f'项目 {args.project} · {cwd}\nCodex CLI · {cli}', flush=True)
            subprocess.run([cli, '--version'], cwd=ROOT, env=env, check=True, timeout=10)
            return subprocess.run([cli, 'login', 'status'], cwd=ROOT, env=env, timeout=10).returncode
        prompt = sys.stdin.buffer.read()
        if not prompt.strip():
            raise ValueError('请从标准输入传入任务内容')
        command, env = task_command(workspace, write=args.write, json_events=args.json,
                                    model=args.model, reasoning_effort=args.reasoning_effort)
        return subprocess.run(command, cwd=ROOT, env=env, input=prompt).returncode
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f'Codex 派单失败：{error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
