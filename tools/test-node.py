"""Run the Python regressions against an already built node, several at a time.

Every tests/test_*.py belongs to exactly one group, so a new file runs in CI
without being listed. Leaving one out needs a stated reason below.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT), str(ROOT / 'tools')]
from network_components import host  # noqa: E402
from node_package import PackageFiles  # noqa: E402

GROUPS = {
    # Release tooling. Needs no built node.
    'packaging': {'network_bench', 'node_package_assets', 'node_publish', 'node_release'},
    # Runs inside Ubuntu 22.04 against its Git 2.34.1.
    'old-git': {'codex_delegation', 'codex_worktrees', 'git_history'},
    # Runs in the Android workflow, next to the APK it checks.
    'android': {'android_apk', 'android_native_build'},
    # File sync of the retired workbench. build-node-release.py leaves these
    # modules out of the package, so CI does not run them.
    'retired': {'cache_manager', 'cloud_changes', 'local_changes', 'mutagen_backend', 'project_sync',
                'sync_acceleration', 'sync_permissions', 'sync_recovery', 'sync_tasks'},
}
# Linux runs the whole node group. Windows repeats what depends on its own
# processes, pipes, paths, ACLs and PowerShell, or drives the shipped programs.
WINDOWS = (
    'agent_component_update', 'agent_job', 'agent_probe', 'agent_scaling', 'cc_history_migration', 'cc_terminal',
    'console_backend', 'console_proxy', 'dispatch_d0', 'github_events', 'input_delivery', 'native_codex',
    'native_copy_concurrency', 'native_http', 'native_peer', 'native_system', 'node_codex_dispatch',
    'skill_references', 'storage_lifetime', 'wevia_capabilities', 'wevia_manage', 'wevia_storage', 'wevia_update',
    'windows_compat',
    'agent_console.AgentConsoleTest.test_history_and_each_sdk_mutation_are_independent',
    'agent_platform.AgentPlatformTest.test_windows_cache_leaves_nested_junction_target_intact',
    'agent_recovery.RecoveryTest.test_native_rejected_handshake_ends_worker_and_keeps_input',
    'dashboard.WorkbenchCheck.test_native_worker_keeps_input_open_between_messages',
    'dashboard.WorkbenchCheck.test_native_questions_plan_permissions_and_interrupt_use_control_protocol',
    'dashboard.WorkbenchCheck.test_large_output_is_bounded_and_reconnects_at_exact_partial_record_offset',
    'failure_recovery.FailureRecoveryCheck.test_messages_survive_restart_and_stale_controls_do_not_replay',
    'runtime_switch.RuntimeSwitchCheck.test_worker_does_not_inject_pins_and_preserves_native_environment',
    'native_mesh.ProjectStoragePathsTest',
    'node_routing.NodeRoutingTest.test_panel_exit_stops_node_and_receiver_preserves_receiver_settings',
)
# Independent multi-node cases. Run one by one, they no longer hold up the rest.
SPLIT = {'native_mesh'}
# Start the longest first so that none is left running alone at the end.
FIRST = ('native_mesh.MeshTransportTest.test_legacy_migration', 'native_mesh.MeshTransportTest.test_late_one_way',
         'git_history', 'native_peer', 'dashboard', 'mesh_project_sync', 'native_http', 'native_mesh')
# A member lends spare bandwidth only while that speeds the transfer up, so on a
# busy machine the node correctly declines. Run these after everything else.
ALONE = ('native_mesh.MeshTransportTest.test_borrowed_ranges',)
TIMEOUT = 300


def discovered():
    return {path.stem.removeprefix('test_') for path in (ROOT / 'tests').glob('test_*.py')}


def cases(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from cases(item)
        else:
            yield item.id().removeprefix('tests.test_')


def selected(group, windows):
    listed = set().union(*GROUPS.values())
    if missing := listed - discovered():
        raise ValueError(f'已删除或改名的测试仍列在 tools/test-node.py 中：{sorted(missing)}')
    if group != 'node':
        return sorted(GROUPS[group])
    return list(WINDOWS) if windows else sorted(discovered() - listed)


def split(names):
    for name in names:
        if name in SPLIT:
            yield from cases(unittest.defaultTestLoader.loadTestsFromName('tests.test_' + name))
        else:
            yield name


def inherited():
    """Leave out the settings of a node, workbench or Claude session running this."""
    prefixes = ('WEVIA_', 'WEVIAR_', 'WORKBENCH_', 'CLAUDE', 'RCLONE_')
    return {name: value for name, value in os.environ.items()
            if name.startswith('WEVIA_TEST_') or not name.startswith(prefixes)}


def programs(arch):
    """Point the tests at this build. Return what is still missing."""
    windows = arch.startswith('windows-')
    package = PackageFiles(arch)
    required = [ROOT / path for path in package.restore.values()]
    rclone = ROOT / package.restore[package.tools + package.rclone]
    env = {**inherited(), 'WEVIA_TEST_BINARY': str(ROOT / package.restore[package.launcher])}
    if rclone.is_file():
        env['PATH'] = str(rclone.parent) + os.pathsep + env.get('PATH', '')
        env['WEVIA_TEST_LIFETIME_RCLONE'] = str(rclone)
        if not windows:
            env['WEVIA_TEST_PAIRED_RCLONE'] = str(rclone)
    env['WEVIA_TEST_TERMINAL'] = str(ROOT / package.restore[package.terminal])
    missing = [str(path.relative_to(ROOT)) for path in required if not path.is_file()]
    if not windows and not (shutil.which('sshd') or Path('/usr/sbin/sshd').is_file()):
        missing.append('OpenSSH Server')
    return env, missing


def run(name, env):
    started = time.monotonic()
    posix = os.name == 'posix'
    with subprocess.Popen([sys.executable, '-B', '-m', 'unittest', '-v', 'tests.test_' + name], cwd=ROOT, env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          start_new_session=posix) as child:
        try:
            output, code = child.communicate(timeout=TIMEOUT)[0], child.returncode
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL) if posix else child.kill()
            output, code = child.communicate()[0] + f'\n超过 {TIMEOUT} 秒仍未结束。\n'.encode(), 1
    text = output.decode('utf-8', 'replace')
    ran = re.search(r'^Ran (\d+) tests? in', text, re.M)
    count = int(ran[1]) if ran else 0
    return name, time.monotonic() - started, code or not count, count, re.findall(r"\.\.\. skipped ['\"](.+)['\"]", text), text


def main():
    sys.stdout.reconfigure(encoding='utf-8', errors='replace', line_buffering=True)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('tests', nargs='*', help='只运行这些测试，例如 native_http 或 native_mesh.ProjectRegistryTest')
    parser.add_argument('--group', choices=('node', 'packaging', 'old-git'), default='node')
    parser.add_argument('--jobs', type=int, default=min(4, os.cpu_count() or 1))
    args = parser.parse_args()
    arch = host()
    names = args.tests or selected(args.group, arch.startswith('windows-'))
    env = inherited()
    if args.group == 'node':
        env, missing = programs(arch)
        # Only the cross-UID tests need to launch a process as another user.
        if not args.tests and 'account_boundaries' in names and not arch.startswith('windows-'):
            if not shutil.which('sudo') or subprocess.run(
                    ['sudo', '-n', '-u', 'nobody', '--', 'true'], capture_output=True).returncode:
                parser.error('完整 Linux 套件的 account_boundaries 需要 sudo -n -u nobody 来验证跨账户隔离。')
        if missing and not args.tests:
            parser.error('缺少 ' + '、'.join(missing) + '。先构建发行包，或用 tools/prepare-node-release.py restore 取出已有 ZIP 的组件。')
    order = {name: index for index, name in enumerate(FIRST)}
    rank = lambda name: min((index for prefix, index in order.items() if name.startswith(prefix)), default=len(FIRST))
    started, results = time.monotonic(), []
    names = sorted(split(names), key=rank)
    alone = [name for name in names if name.startswith(ALONE)]
    for jobs, batch in ((args.jobs, [name for name in names if name not in alone]), (1, alone)):
        with ThreadPoolExecutor(jobs) as pool:
            for done in as_completed([pool.submit(run, name, env) for name in batch]):
                results.append(result := done.result())
                name, seconds, failed, count, skipped, _ = result
                print(f"{'失败' if failed else '通过'} {seconds:6.1f} 秒 {count:4} 项{f'（跳过 {len(skipped)}）' if skipped else ''}  {name}")
    for reason, count in Counter(reason for result in results for reason in result[4]).most_common():
        print(f'跳过 {count} 项：{reason}')
    failures = [result for result in results if result[2]]
    for name, _, _, _, _, text in failures:
        print(f'\n===== {name} =====\n{text}')
    total, skipped = sum(result[3] for result in results), sum(len(result[4]) for result in results)
    print(f'\n{total - skipped} 项已执行，{skipped} 项跳过，用时 {time.monotonic() - started:.0f} 秒。')
    if failures:
        print('失败：' + '、'.join(result[0] for result in failures))
    return bool(failures)


if __name__ == '__main__':
    raise SystemExit(main())
