"""Reviewed three-way synchronization; snapshots never change under the editor."""
from contextlib import contextmanager, suppress
import difflib
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import json
import os
from pathlib import Path
import re
import shutil
import shlex
import sys
import tempfile
import subprocess
import uuid

import bridge
import git_history


def workbench():
    import workbench as wb
    return wb


@contextmanager
def locked(project_id):
    with (workbench().runtime_folder(project_id) / 'sync.lock').open('a') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        yield


def target(root, name, *, allow_directory=False):
    relative = bridge.safe_relative(name)
    path = root / relative
    if path.is_symlink() or any(p.is_symlink() for p in path.parents if p != root.parent):
        raise ValueError('同步路径包含符号链接：' + name)
    if path.exists() and not path.is_file() and not (allow_directory and path.is_dir()):
        raise ValueError('同步目标不是普通文件：' + name)
    return path


def stamp(root, name):
    path = target(root, name, allow_directory=True)
    return bridge.fingerprint(path) if path.is_file() else None


def workspace_stamp(root,name,reference):
    return bridge.local_fingerprint(stamp(root,name),reference,bridge.filesystem_permissions(str(root))[1])


def copy_file(source, destination, name):
    src = target(source, name, allow_directory=True)
    dst = target(destination, name, allow_directory=True)
    if src.is_file():
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
    elif dst.is_file():
        dst.unlink()


def text(path):
    if not path.is_file():
        return None
    data = path.read_bytes()
    try:
        return data.decode('utf-8') if b'\0' not in data else None
    except UnicodeDecodeError:
        return None


def load(project_id, plan_id):
    if not isinstance(plan_id, str) or not re.fullmatch(r'm_[a-f0-9]{24}', plan_id):
        raise ValueError('无效的同步预览')
    root = workbench().runtime_folder(project_id) / 'sync-plans' / plan_id
    plan = workbench().read(root / 'plan.json')
    if not plan:
        raise ValueError('同步预览不存在，请重新扫描')
    return root, plan


def summary(plan):
    return {key: plan[key] for key in ('id', 'revision', 'status', 'created_at', 'files')} | {
        'unresolved': sum(not item['resolved'] for item in plan['files']),
        'error': plan.get('error'),
        'bidirectional': plan.get('bidirectional', False),
        'git':plan.get('git'),
        'local_permissions':plan.get('local_permissions'),
        'operation':plan.get('operation'),
        'cloud_version':plan.get('cloud_version'),'captured_at':plan.get('captured_at'),
        'history_only':plan.get('history_only',False),
    }


def publish(project_id, root, plan):
    wb = workbench()
    plan['revision'] = uuid.uuid4().hex
    bridge.save(root / 'plan.json', plan)
    value = summary(plan)
    if not plan.get('history_only'):bridge.save(wb.folder(project_id) / 'sync.json', value)
    wb.live.notify(project_id)
    return value


def current(project_id):
    wb = workbench()
    return wb.read(wb.folder(project_id) / 'sync.json')


@contextmanager
def draft_directory(project_id):
    root = workbench().runtime_folder(project_id) / 'sync-plans' / ('m_' + uuid.uuid4().hex[:24])
    root.mkdir(parents=True)
    try:
        yield root
    except BaseException:
        shutil.rmtree(root)
        raise


def transfer_snapshot(config, capture, destination, references=(), **options):
    expected=capture.get('content_manifest')
    destination=Path(destination)
    if expected is not None:
        present=bridge.manifest(destination) if destination.exists() else {}
        if destination.exists() and present==expected:return {'transport':'cached','files':0}
        choices=[*references,options.get('copy_dest')]
        for reference in choices:
            if reference is None:continue
            reference=Path(reference)
            if not reference.is_dir() or reference==destination:continue
            if present.keys()-expected.keys() and not options.get('delete'):continue
            if bridge.manifest(reference)!=expected:continue
            destination.mkdir(parents=True,exist_ok=True)
            bridge.command(['rsync','-rltp',*(['--delete'] if options.get('delete') else []),str(reference)+'/',str(destination)+'/'])
            if bridge.manifest(destination)!=expected:raise RuntimeError('复用的快照在复制时发生变化，请重新扫描')
            return {'transport':'local_copy','files':0}
    source = config['host'] + ':' + capture['path'] + '/'
    for attempt in range(2):
        try:
            return bridge.transfer(source, str(destination) + '/', config['host'], **options)
        except RuntimeError as error:
            cause = error.__cause__
            # A frozen download can be resumed safely after an early transport
            # disconnect. Do not retry timeouts or filesystem/data errors.
            if attempt or not isinstance(cause, subprocess.CalledProcessError) or cause.returncode not in (10, 12, 255):
                raise


def report(reporter,stage,**values):
    if reporter:reporter(stage,**values)


def prepare_git(project_id,reporter=None):
    wb=workbench()
    with locked(project_id),draft_directory(project_id) as root:
        if not wb.state(project_id).get('prepared'):raise ValueError('项目尚未初始化，先启动项目会话')
        report(reporter,'git_history')
        cloud=wb.rpc(project_id,'git_sync_action',action='describe')['state']
        history=git_history.prepare(project_id,cloud)
        if history.get('ready') and history['local'].get('head'):
            cache=wb.runtime_folder(project_id)/'history.git'
            local_links=git_history.tree_entries(cache,history['local']['head'])
            cloud_links=git_history.tree_entries(cache,cloud['head']) if cloud.get('head') else {}
            history['changed_gitlinks']=[os.fsdecode(p) for p,e in local_links.items() if e[0]==b'160000' and e!=cloud_links.get(p)]
        plan={'id':root.name,'status':'review','created_at':wb.now(),'files':[],'history_only':True,
              'workspace':wb.config(project_id)['workspace'],'host':wb.config(project_id)['host'],
              'remote_root':wb.state(project_id)['remote_root'],'git':history}
        value = publish(project_id,root,plan)
        bridge.save(wb.folder(project_id)/'git-preview.json', {'id':plan['id']})
        return value


def prepare(project_id,reporter=None):
    import cloud_changes
    wb = workbench()
    with locked(project_id), draft_directory(project_id) as root:
        config = wb.config(project_id)
        if not wb.state(project_id).get('prepared'):
            raise ValueError('项目尚未初始化，先启动项目会话')
        for name in ('local', 'cloud', 'result'):
            (root / name).mkdir()
        before = bridge.manifest(wb.baseline_path(project_id))
        shutil.copytree(wb.baseline_path(project_id), root / 'base')
        old = current(project_id)
        old_root = old_plan = None
        if old:
            with suppress(ValueError):
                old_root, old_plan = load(project_id, old['id'])
        # The last frozen cloud tree is usually much closer than the common
        # baseline. rsync still checks content; it never writes to this reference.
        reference = old_root / 'cloud' if old_root and (old_root / 'cloud').is_dir() else wb.baseline_path(project_id)
        capture_id = 's_' + uuid.uuid4().hex[:24]
        generation=cloud_changes.status(project_id).get('generation')
        report(reporter,'capturing',snapshot=capture_id)
        try:
            capture = wb.rpc(project_id, 'capture', snapshot=capture_id, data_paths=config['data_paths'])
            captured_at=wb.now()
            report(reporter,'transferring')
            transfer_snapshot(config, capture, root / 'cloud', references=(wb.runtime_folder(project_id)/'candidate',),copy_dest=reference)
        finally:
            with suppress(subprocess.SubprocessError, RuntimeError, OSError):
                try:report(reporter,'releasing')
                finally:wb.rpc(project_id, 'release', snapshot=capture_id)
                report(reporter,'snapshot_released')
        cloud = bridge.manifest(root / 'cloud')
        report(reporter,'git_history')
        try:
            history=git_history.prepare(project_id,capture['git_state'])
        except (RuntimeError, ValueError, OSError) as error:
            history={'ready':False,'error':str(error),'reason':'Git 历史预览失败，可重新扫描；文件预览仍保留'}
        base_paths, local_paths = wb.local_changes.inputs(project_id)
        workspace = Path(config['workspace'])
        windows,posix_modes=bridge.filesystem_permissions(str(workspace))
        modes=None if posix_modes else {**cloud,**before}
        local_versions, _ = wb.local_changes.fingerprints(local_paths, {},modes=modes)
        local_changed = {p for p in base_paths.keys() | local_paths.keys() if before.get(p) != local_versions.get(p)}
        cloud_changed = {p for p in before.keys() | cloud.keys() if before.get(p) != cloud.get(p)}
        changed = sorted(local_changed | cloud_changed)
        report(reporter,'comparing',files=len(changed))
        if old_plan and old_plan['status'] not in ('review','git_changed'):old_plan = None
        rows = []
        previous_rows = {r['path']:r for r in (old_plan or {}).get('files',[])}
        for path in changed:
            local = workspace_stamp(workspace,path,before.get(path) or cloud.get(path))
            copy_file(workspace, root / 'local', path)
            if local is not None:(root/'local'/path).chmod(0o700 if local.endswith(':x') else 0o600)
            if stamp(root / 'local', path) != local or workspace_stamp(workspace,path,local) != local:
                raise ValueError('本机文件在扫描时发生变化，请重新扫描：' + path)
            row = {'path': path, 'base': before.get(path), 'local': local, 'cloud': cloud.get(path),
                   'resolved': True, 'resolution': 'cloud', 'conflicted': False,
                   'local_changed': path in local_changed, 'cloud_changed': path in cloud_changed}
            copy_file(root / 'cloud', root / 'result', path)
            if local == cloud.get(path):
                row['resolution'] = 'same'
            elif local is not None and cloud.get(path) is not None and local[:64]==cloud[path][:64]:
                executable=local.endswith(':x') if cloud[path][-2:]==before.get(path,'')[-2:] else cloud[path].endswith(':x')
                (root/'result'/path).chmod(0o700 if executable else 0o600)
                row['resolution']='permissions'
            elif cloud.get(path) == before.get(path):
                copy_file(root / 'local', root / 'result', path)
                row['resolution'] = 'local'
            elif local != before.get(path):
                versions = [root / side / path for side in ('local', 'base', 'cloud')]
                readable = all(not p.exists() or text(p) is not None for p in versions)
                if local is not None and cloud.get(path) is not None and readable:
                    # Git handles overlapping edits, insertions and add/add conflicts.
                    base = versions[1]
                    if not base.exists():
                        base = root / 'empty-base'
                        base.write_bytes(b'')
                    merged = subprocess.run(['git', 'merge-file', '-p', '--diff3',
                        '-L', 'WORKBENCH_LOCAL', '-L', 'WORKBENCH_BASE', '-L', 'WORKBENCH_CLOUD',
                        str(versions[0]), str(base), str(versions[2])], capture_output=True)
                    if merged.returncode < 0 or merged.returncode >= 128:
                        raise RuntimeError(merged.stderr.decode(errors='replace'))
                    destination = root / 'result' / path
                    destination.write_bytes(merged.stdout)
                    executable = local.endswith(':x') if cloud[path][-2:] == before.get(path, '')[-2:] else cloud[path].endswith(':x')
                    destination.chmod(0o755 if executable else 0o644)
                    row.update(resolution='auto', resolved=merged.returncode == 0, conflicted=merged.returncode != 0)
                else:
                    row.update(resolved=False, conflicted=True, resolution='unresolved')
            # Re-scanning preserves saved decisions when all three inputs are unchanged.
            previous = previous_rows.get(path)
            if previous and previous['resolved'] and previous['resolution'] in ('manual', 'local', 'cloud', 'delete') and all(
                    previous[k] == row[k] for k in ('base', 'local', 'cloud')):
                copy_file(old_root / 'result', root / 'result', path)
                row.update(resolved=True, resolution=previous['resolution'])
            row['result'] = stamp(root / 'result', path)
            rows.append(row)
        if bridge.manifest(wb.baseline_path(project_id)) != before:
            raise ValueError('同步基线已变化，请重新扫描')
        if 'local' in history:git_history.assert_state(workspace,history['local'],index=True)
        report(reporter,'publishing')
        plan = {'id': root.name, 'status': 'review', 'bidirectional': True, 'created_at': wb.now(), 'files': rows,
                'baseline': before, 'workspace': str(workspace), 'host': config['host'],
                'remote_root': wb.state(project_id)['remote_root'],'git':history,
                'local_permissions':'windows-user' if windows else 'posix-user',
                'cloud_version':cloud_changes.version(cloud),'captured_at':captured_at}
        bridge.save(wb.folder(project_id) / 'changes.json', sorted(cloud_changed))
        value = publish(project_id, root, plan)
        cloud_changes.checked(project_id,generation,cloud,captured_at)
        if old and old['id'] != plan['id']:
            with suppress(OSError, ValueError):
                previous_root, _ = load(project_id, old['id'])
                if old.get('operation') and old['status']!='applied':
                    previous=wb.read(previous_root/'plan.json')
                    previous['superseded_by']=plan['id'];bridge.save(previous_root/'plan.json',previous)
                else:shutil.rmtree(previous_root)
        return value


def checked(root, plan, revision):
    if revision != plan['revision']:
        raise ValueError('同步预览已被更新，请重新打开；你的编辑内容仍保留在输入框')
    if plan['status'] != 'review':
        raise ValueError('这份预览已经应用，请重新扫描')


def row_for(plan, path):
    row = next((r for r in plan['files'] if r['path'] == path), None)
    if row is None:
        raise ValueError('文件不在这份同步预览中')
    return row


PREVIEW_BYTES = 512 * 1024


def preview(file):
    if not file.is_file():
        return dict(exists=False, text=None, binary=False, limited=False, size=0, executable=False)
    with file.open('rb') as stream:
        meta = os.fstat(stream.fileno())
        limited = meta.st_size > PREVIEW_BYTES
        data = stream.read(8192)
        binary = b'\0' in data
        value = None
        if not binary and not limited:
            data += stream.read(PREVIEW_BYTES + 1 - len(data))
            limited = len(data) > PREVIEW_BYTES
            binary = b'\0' in data
            if not limited and not binary:
                try:
                    value = data.decode('utf-8')
                except UnicodeDecodeError:
                    binary = True
    return dict(exists=True, text=value, binary=binary, limited=limited,
                size=meta.st_size, executable=bool(meta.st_mode & 0o111))


def detail(project_id, plan_id, path, *, include_diffs=False):
    with locked(project_id):
        root, plan = load(project_id, plan_id)
        row = row_for(plan, path)
        versions = {side:preview(target(root / side, path, allow_directory=True))
                    for side in ('base','local','cloud','result')}
    output = {'plan':summary(plan), 'file':row, 'versions':versions}
    if include_diffs:
        diffs = output['diffs'] = {}
        for side, label in (('local','本机'),('cloud','云端')):
            a, b = versions['base'], versions[side]
            if a['binary'] or b['binary']:
                diffs[side] = '二进制文件，请查看文件大小并选择保留的版本。'
            elif a['size'] + b['size'] > 128 * 1024 or any((v['text'] or '').count('\n') > 2000 for v in (a,b)):
                diffs[side] = '文件较大，已略过逐行差异。'
            else:
                diffs[side] = ''.join(difflib.unified_diff((a['text'] or '').splitlines(True),
                    (b['text'] or '').splitlines(True),fromfile='共同基线',tofile=label))
    return output


def resolve(project_id, plan_id, revision, path, choice, content=None, executable=False):
    with locked(project_id):
        root, plan = load(project_id, plan_id)
        checked(root, plan, revision)
        if plan.get('automatic') and (current(project_id) or {}).get('id')!=plan_id:
            raise ValueError('文件版本已更新，请重新打开当前同步预览')
        row = row_for(plan, path)
        if row.get('resolution') == 'structure':
            raise ValueError('文件与目录结构冲突，请在工作区调整对应路径后重新扫描')
        result = target(root / 'result', path)
        if choice in ('local', 'cloud'):
            copy_file(root / choice, root / 'result', path)
        elif choice == 'delete':
            result.unlink(missing_ok=True)
        elif choice == 'manual':
            if not isinstance(content, str) or type(executable) is not bool:
                raise ValueError('合并内容或可执行标记无效')
            if re.search(r'^(<<<<<<< WORKBENCH_LOCAL|\|\|\|\|\|\|\| WORKBENCH_BASE|>>>>>>> WORKBENCH_CLOUD)\r?$', content, re.M):
                raise ValueError('合并结果仍有冲突标记，请处理后再保存')
            result.parent.mkdir(parents=True, exist_ok=True)
            result.write_bytes(content.encode('utf-8'))
            result.chmod(0o755 if executable else 0o644)
        else:
            raise ValueError('无效的合并方式')
        row.update(resolved=True, resolution=choice, result=stamp(root / 'result', path))
        plan.pop('error', None)
        return publish(project_id, root, plan)


def checkpoint(project_id,root,plan,stage,**values):
    operation=plan.setdefault('operation',{'id':'a_'+uuid.uuid4().hex,'started_at':workbench().now()})
    operation.update(stage=stage,updated_at=workbench().now(),error=None,**values)
    plan.pop('error',None)
    publish(project_id,root,plan)


def merged_baseline(plan):
    result=dict(plan['baseline'])
    for row in plan['files']:
        if row['result'] is None:result.pop(row['path'],None)
        else:result[row['path']]=row['result']
    return result


def finish_apply(project_id,root,plan):
    wb=workbench()
    bridge.save(wb.folder(project_id)/'changes.json',[])
    (wb.folder(project_id)/'changes.patch').write_bytes(b'')
    plan.update(status='applied',applied_at=wb.now())
    checkpoint(project_id,root,plan,'complete')
    wb.append(project_id,'event','已完成双端文件同步，共 '+str(len(plan['files']))+' 个文件。',operation_id=plan['operation']['id'])
    return summary(plan)


def apply(project_id, plan_id, revision, include_git=None,reporter=None,task_id=None):
    import base64
    wb = workbench()
    with locked(project_id):
        root, plan = load(project_id, plan_id)
        if plan.get('history_only'):raise ValueError('Git 历史预览不写入工作文件，请使用 Git 操作按钮')
        if plan['status'] == 'applied':
            return summary(plan)  # A repeated click never writes twice.
        checked(root, plan, revision)
        if any(not r['resolved'] for r in plan['files']):
            raise ValueError('还有未解决的冲突，请先保存各文件的合并结果')
        c = wb.config(project_id)
        if not plan.get('local_permissions'):raise ValueError('本地权限处理已更新，请重新扫描预览后再应用')
        if (c['workspace'], c['host'], wb.state(project_id)['remote_root']) != (
                plan['workspace'], plan['host'], plan['remote_root']):
            raise ValueError('项目同步位置已变化，请重新扫描')
        workspace=Path(plan['workspace'])
        # Recover the narrow rename interval before baseline_path can initialize
        # a missing baseline from legacy data.
        baseline=wb.runtime_folder(project_id)/'baseline';previous=root/'previous-baseline'
        if not baseline.exists() and previous.is_dir():previous.rename(baseline)
        baseline=wb.baseline_path(project_id)
        operation=plan.get('operation') or {}
        def mark(stage,**values):
            checkpoint(project_id,root,plan,stage,**values)
            report(reporter,stage)
        if operation.get('stage')=='baseline_pending' and bridge.manifest(baseline)==merged_baseline(plan):
            if previous.exists():shutil.rmtree(previous)
            return finish_apply(project_id,root,plan)
        history=plan.get('git') or {}
        if include_git is None:include_git=operation.get('include_git',bool(history.get('ready')) and all(history[s].get('available') for s in ('local','cloud')))
        if type(include_git) is not bool:raise ValueError('Git 历史同步选项无效')
        if operation and include_git!=operation.get('include_git'):raise ValueError('继续同步需沿用原来的 Git 历史选项；要修改请重新扫描')
        if include_git and not history.get('ready'):raise ValueError('Git 历史尚未准备好，请重新扫描')
        def preflight():
            if bridge.manifest(baseline) != plan['baseline']:
                raise ValueError('同步基线已更新，请重新扫描')
            for row in plan['files']:
                if workspace_stamp(workspace,row['path'],row['local']) not in (row['local'],row['result']):
                    raise ValueError('本机文件在预览后有新改动，未覆盖；请重新扫描：' + row['path'])
                if stamp(root / 'result', row['path']) != row['result']:
                    raise ValueError('合并草稿发生变化，请重新打开预览')
            if 'local' in history:
                actual=git_history.describe(workspace)
                if any(actual.get(k)!=history['local'].get(k) for k in ('available','head','branch')):
                    raise ValueError('本机 Git 分支在预览后变化，请重新扫描')
        try:
            preflight()
            mark('preparing',include_git=include_git,task_id=task_id)
            if include_git:
                history=git_history.exchange(project_id,history)
                plan['git']=history
                bridge.save(root/'plan.json',plan)
            for name in ('before', 'after', 'next-baseline'):
                if (root / name).exists():
                    shutil.rmtree(root / name)
                (root / name).mkdir()
            shutil.copytree(baseline, root / 'next-baseline', dirs_exist_ok=True)
            writes = []
            changed_bytes = sum((root / 'result' / row['path']).stat().st_size for row in plan['files']
                                if row['result'] is not None and row['cloud'] != row['result'])
            upload = 'u_' + plan_id[2:] if changed_bytes > 1024 * 1024 else None
            for row in plan['files']:
                path = row['path']
                copy_file(workspace, root / 'before', path)
                actual=workspace_stamp(workspace,path,row['local'])
                if actual is not None:(root/'before'/path).chmod(0o700 if actual.endswith(':x') else 0o600)
                copy_file(root / 'result', root / 'after', path)
                copy_file(root / 'result', root / 'next-baseline', path)
                item = {'path': path, 'expected': row['cloud'], 'result': row['result']}
                if row['cloud'] != row['result']:
                    file = root / 'result' / path
                    if upload and file.is_file():
                        item['staged'] = True
                    else:
                        item['content'] = base64.b64encode(file.read_bytes()).decode() if file.exists() else None
                writes.append(item)
            patch = root / 'sync.patch'
            local_changes = bridge.patch_for(root / 'before', root / 'after', workspace, patch)
            args = ['git', 'apply', '-p2', '--whitespace=nowarn']
            apply_env={**os.environ,'GIT_CEILING_DIRECTORIES':str(workspace.parent)}
            if local_changes:
                bridge.command(args + ['--check', str(patch)], cwd=workspace,env=apply_env)
            arguments={'files':writes}
            if 'cloud' in history:arguments['git_expected']=history['cloud']
            mark('cloud_pending')
            if upload:
                arguments['upload'] = upload
                report(reporter, 'transferring', snapshot=upload)
                try:
                    with tempfile.TemporaryDirectory(dir=root) as staging:
                        for index, item in enumerate(writes):
                            if item.get('staged'):
                                shutil.copyfile(root / 'result' / item['path'], Path(staging) / str(index))
                        remote = c['host'] + ':' + plan['remote_root'] + '/control/snapshots/' + upload + '/'
                        bridge.transfer(staging + '/', remote, c['host'])
                    wb.rpc(project_id, 'sync_apply', **arguments)
                finally:
                    try:
                        wb.rpc(project_id, 'release', snapshot=upload)
                        report(reporter, 'snapshot_released')
                    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
                        print('同步暂存清理待重试：' + str(error), file=sys.stderr)
            else:
                wb.rpc(project_id, 'sync_apply', **arguments)
            plan['cloud_applied'] = True
            mark('cloud_applied')
            # The cloud check can take a network round trip; recheck local inputs.
            preflight()
            mark('local_pending')
            if local_changes:
                bridge.command(args + [str(patch)], cwd=workspace,env=apply_env)
            mark('local_applied')
            bridge.user_file_permissions(workspace,[(target(workspace,row['path']),bool(row['result'] and row['result'].endswith(':x'))) for row in plan['files'] if row['result'] is not None])
            for row in plan['files']:
                if workspace_stamp(workspace,row['path'],row['result']) != row['result']:
                    raise RuntimeError('写回后文件发生变化，请重新扫描：' + row['path'])
            mark('permissions_applied')
            # Publish the common baseline only after the reviewed files were applied.
            mark('baseline_pending')
            if previous.exists():shutil.rmtree(previous)
            baseline.rename(previous)
            try:
                (root / 'next-baseline').rename(baseline)
            except OSError:
                previous.rename(baseline)
                raise
            shutil.rmtree(previous)
            return finish_apply(project_id,root,plan)
        except Exception as exc:
            message = str(exc)
            if isinstance(exc, subprocess.CalledProcessError) and exc.stderr:
                message = exc.stderr.decode(errors='replace').strip()
            plan['error'] = message + ('。合并结果已写入云端；请重新扫描核对两端状态。' if plan.get('cloud_applied') else '')
            if plan.get('operation'):plan['operation'].update(error=message,updated_at=wb.now())
            publish(project_id, root, plan)
            raise ValueError(plan['error']) from exc


def git_action(project_id,plan_id,revision,side,action,allow_unrelated=False,reporter=None):
    wb=workbench()
    if side not in ('local','cloud') or action not in ('exchange','ff','merge','align','continue','abort','gitlinks','gitlinks-proxy') or type(allow_unrelated) is not bool:
        raise ValueError('无效的 Git 操作')
    with locked(project_id):
        root,plan=load(project_id,plan_id);checked(root,plan,revision)
        history=plan.get('git') or {}
        if not history.get('ready'):raise ValueError('请先重新扫描 Git 历史')
        c=wb.config(project_id)
        if (c['workspace'],c['host'],wb.state(project_id)['remote_root'])!=(plan['workspace'],plan['host'],plan['remote_root']):
            raise ValueError('项目同步位置已变化，请重新扫描')
        if action=='exchange':
            history=git_history.exchange(project_id,history);plan['git']=history
            value=publish(project_id,root,plan)
            wb.append(project_id,'event','已交换本机与云端 Git 历史，保留当前分支、暂存区和工作文件。')
            return {'ok':True,'plan':value,'output':'已交换提交、分支及标签历史；当前分支和工作区保留。'}
        other='cloud' if side=='local' else 'local'
        target=history[other].get('head')
        try:
            import project_sync
            with project_sync.git_guard(project_id) as (controller,lease):
                history=git_history.exchange(project_id,history);plan['git']=history
                if action in ('gitlinks','gitlinks-proxy'):
                    if side!='cloud':raise ValueError('请选择从本地更新云端子模块')
                    locations=controller.call('gitlinks_locations',lease=lease,expected=history[side],target=target)
                    staging={};shallow_roots={}
                    for module in locations['items']:
                        staging[module['path']]=module['staging']
                        source=Path(c['workspace'])/module['path']
                        if Path(git_history.output(source,'rev-parse','--show-toplevel')).resolve()!=source.resolve():raise ValueError('本地子模块未初始化：'+module['path'])
                        objects=git_history.output(source,'rev-parse','--absolute-git-dir')+'/objects/'
                        shallow=Path(objects).parent/'shallow'
                        if shallow.exists():shallow_roots[module['path']]=shallow.read_text().splitlines()
                        existing=module['existing_objects']
                        names=[p.relative_to(objects).as_posix() for p in Path(objects).glob('*/*') if p.is_file() and not p.is_symlink()
                               and re.fullmatch(r'(?:[0-9a-f]{2}/(?:[0-9a-f]{38}|[0-9a-f]{62})|pack/pack-[0-9a-f]+\.(?:pack|idx))',p.relative_to(objects).as_posix())
                               and existing.get(p.relative_to(objects).as_posix())!=p.stat().st_size]
                        if not names:continue
                        with tempfile.TemporaryFile() as listing,tempfile.TemporaryFile() as archive_log:
                            listing.write(b'\0'.join(os.fsencode(n) for n in names)+b'\0');listing.seek(0)
                            with subprocess.Popen(['tar','-C',objects,'--null','--no-recursion','-T','-','-cf','-'],stdin=listing,stdout=subprocess.PIPE,stderr=archive_log) as archive:
                                transport=list(bridge.SSH);host=c['host']
                                if action=='gitlinks-proxy':
                                    if wb.NODE_STATE or host != wb.legacy_ssh_host(wb.STATE):
                                        raise ValueError('此项目未配置代理 SSH 入口')
                                    i=transport.index('ProxyCommand=none');del transport[i-1:i+1];host=f'{host}-proxy'
                                command=[*transport,'-o','Compression=no',host,'tar -xf - -C '+shlex.quote(module['staging'])]
                                try:
                                    transfer=subprocess.Popen(command,stdin=archive.stdout,stdout=sys.stdout,stderr=subprocess.PIPE)
                                    archive.stdout.close()
                                    while True:
                                        try:_,errors=transfer.communicate(timeout=1);break
                                        except subprocess.TimeoutExpired:
                                            if reporter:reporter('updating_data')
                                    archive.wait(timeout=30);archive_log.seek(0);archive_errors=archive_log.read()
                                    if transfer.returncode or archive.returncode:raise RuntimeError((errors+archive_errors).decode(errors='replace'))
                                except BaseException:
                                    archive.terminate()
                                    if 'transfer' in locals() and transfer.poll() is None:transfer.terminate();transfer.wait()
                                    raise
                    if reporter:reporter('publishing_data')
                    result=controller.call('gitlinks',lease=lease,expected=history[side],target=target,source=None,staging=staging,shallow_roots=shallow_roots)
                    result=controller.align_git(history,side,lease)
                elif action=='align':result=controller.align_git(history,side,lease)
                elif side=='local':result=git_history.action(c['workspace'],action,history[side],target,allow_unrelated)
                else:result=controller.call('git',lease=lease,action=action,expected=history[side],target=target,allow_unrelated=allow_unrelated)
        except (ValueError,RuntimeError,OSError,subprocess.SubprocessError) as error:
            result={'ok':False,'error':'Git 操作结果未完成或尚未确认：'+str(error)}
        plan['status']='git_changed'
        value=publish(project_id,root,plan)
        wb.append(project_id,'event',('本机' if side=='local' else '云端')+' Git '+action+'：'+('完成' if result.get('ok') else '有合并冲突' if result.get('conflicted') else '未完成或结果待确认'))
        return {**result,'plan':value}
