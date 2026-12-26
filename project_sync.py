"""Automatic project synchronization, with one acknowledged common version.

File publication uses an independent write lease and optimistic version checks.
Git mutations retain the idle-turn lease. Tests use separate snapshots.
"""
from contextlib import suppress,contextmanager
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import uuid

import bridge
import git_history
import local_changes
import mutagen_backend
import sync_merge as merge
import sync_runtime

CONTROLLERS = {}
CONTROLLER_LOCK = threading.Lock()


def wb():
    import workbench
    return workbench


def project_id(project):return wb().sessions.project_id(project)


def enabled(project):return wb().config(project_id(project)).get('automatic_sync', True)


def status(project):
    w=wb();project=project_id(project)
    return w.read(w.folder(project)/'project-sync.json', {'phase':'connecting','pending':[], 'history':[], 'git':{}, 'automatic':enabled(project)})


def update(project, **values):
    w=wb();project=project_id(project)
    value={**status(project), **values}
    if value != status(project):
        value['updated_at']=w.now();bridge.save(w.folder(project)/'project-sync.json',value)
        for route in w.sessions.runtimes(project):w.live.notify(route)
    return value


def copy_version(source, destination, name, expected, before_write=None, *, cache=False):
    out = merge.target(destination,name,allow_directory=True)
    if expected is not None and cache:
        out = sync_runtime.cache_target(destination,name)
    if expected is None:
        if before_write:before_write()
        if out.is_file():out.unlink()
        return
    if out.is_file() and bridge.local_fingerprint(bridge.fingerprint(out),expected,bridge.filesystem_permissions(str(destination))[1])==expected:return
    file = merge.target(source,name)
    if not file.is_file():raise ValueError('扫描后文件已变化：'+name)
    out.parent.mkdir(parents=True,exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=out.parent,delete=False) as stream:temporary=Path(stream.name)
    try:
        shutil.copy2(file,temporary)
        temporary.chmod(0o700 if expected.endswith(':x') else 0o600)
        actual=bridge.local_fingerprint(bridge.fingerprint(temporary),expected,bridge.filesystem_permissions(str(destination))[1])
        if actual!=expected:raise ValueError('复制时文件发生变化：'+name)
        if before_write:before_write()
        sync_runtime.remove_empty_directories(out)
        temporary.replace(out)
    finally:temporary.unlink(missing_ok=True)


def decide(root, row):
    path=row['path'];base,local,cloud=(row[k] for k in ('base','local','cloud'))
    row.update(resolved=True,conflicted=False,resolution='cloud')
    if local==cloud:
        row['resolution']='same'
        merge.copy_file(root/'cloud',root/'result',path)
    elif cloud==base:
        merge.copy_file(root/'local',root/'result',path);row['resolution']='local'
    elif local==base:
        merge.copy_file(root/'cloud',root/'result',path)
    else:
        versions=[root/side/path for side in ('local','base','cloud')]
        if local is not None and cloud is not None and all(not p.exists() or merge.text(p) is not None for p in versions):
            empty=root/'empty';empty.write_bytes(b'')
            result=subprocess.run(['git','merge-file','-p','--diff3','-L','WORKBENCH_LOCAL','-L','WORKBENCH_BASE',
                '-L','WORKBENCH_CLOUD',str(versions[0]),str(versions[1] if versions[1].exists() else empty),str(versions[2])],capture_output=True)
            if result.returncode<0 or result.returncode>=128:raise RuntimeError(result.stderr.decode(errors='replace'))
            file=merge.target(root/'result',path);file.parent.mkdir(parents=True,exist_ok=True);file.write_bytes(result.stdout)
            executable=local.endswith(':x') if cloud[-2:]==(base or '')[-2:] else cloud.endswith(':x')
            file.chmod(0o700 if executable else 0o600)
            row.update(resolution='auto',resolved=result.returncode==0,conflicted=result.returncode!=0)
        else:
            merge.copy_file(root/'cloud',root/'result',path)
            row.update(resolved=False,conflicted=True,resolution='unresolved')
    row['result']=merge.stamp(root/'result',path)
    return row


class Coordinator:
    def __init__(self, project):
        self.project=project;self.wake=threading.Event();self.channel=None
        self.base_cache={};self.local_cache={};self.common_version=None;self.history_key=None;self.git_preview_key=None
        self.branch_retry_at=0
        self.thread=None

    def call(self, op, **values):
        if self.channel is None:
            self.channel=wb().live.RemoteFollow(self.project,0,threading.Event(),control_only=True)
        deadline=time.monotonic()+45
        while self.channel.status is None:
            self.channel.next(timeout=.2)
            if time.monotonic()>deadline:raise subprocess.SubprocessError('项目同步连接等待超时')
        self.channel.next(timeout=0)
        return self.channel.roundtrip({'op':'project_sync_'+op,**values},timeout=1800 if op=='gitlinks' else 90)

    def close(self):
        if self.channel is not None:self.channel.close();self.channel=None
        self.common_version=None

    def scan(self):
        project=self.project;w=wb();c=w.config(project)
        base_paths,local_paths=local_changes.inputs(project)
        self.local_paths=local_paths
        base,self.base_cache=local_changes.fingerprints(base_paths,self.base_cache)
        local,self.local_cache=local_changes.fingerprints(local_paths,self.local_cache,
            modes=None if bridge.filesystem_permissions(c['workspace'])[1] else base)
        version=hashlib.sha256(json.dumps(base,sort_keys=True).encode()).hexdigest()
        scope = {k:c[k] for k in ('include_paths','data_paths','reference_files')}
        scope['file_targets'] = [p for p,v in local.items() if v != base.get(p)]
        cloud=self.call('inspect',config=scope,
                        **({'baseline':base} if version!=self.common_version else {}))
        # A cloud addition can collide with an existing Git-ignored local file.
        # Compare its actual bytes instead of inventing a local deletion.
        before=len(local_paths)
        local_changes.include_existing(local_paths,Path(c['workspace']),cloud['changes'],c)
        if len(local_paths)!=before:
            local,self.local_cache=local_changes.fingerprints(local_paths,self.local_cache,
                modes=None if bridge.filesystem_permissions(c['workspace'])[1] else base)
        self.common_version=version
        transport,names=mutagen_backend.sessions(project,cloud['cache'])
        local_delta={p:local.get(p) for p in base.keys()|local.keys() if base.get(p)!=local.get(p)}
        pending=sorted(local_delta.keys()|cloud['changes'].keys())
        previous=status(project)
        if set(pending)!={r['path'] for r in previous.get('pending',[])}:
            update(project,phase='syncing',error=None,uploads=len(local_delta),downloads=len(cloud['changes']),
                pending=[{'path':p,'local_changed':p in local_delta,'local_status':('added' if p not in base else 'deleted' if p not in local else 'modified'),'cloud_changed':p in cloud['changes'],'resolved':True,'resolution':'staging'} for p in pending])
        for name,value in local_delta.items():
            source=Path(c['workspace'])
            if value is not None and not (source/name).exists() and local_paths.get(name)==base_paths.get(name):source=w.baseline_path(project)
            copy_version(source,transport/'outgoing',name,value,cache=True)
        if local_delta:mutagen_backend.flush(names[0],revision=hashlib.sha256(json.dumps(local_delta,sort_keys=True).encode()).hexdigest())
        if any(v is not None for v in cloud['changes'].values()):
            mutagen_backend.flush(names[1],revision=hashlib.sha256(json.dumps(cloud['changes'],sort_keys=True).encode()).hexdigest())
        return base,local,cloud,transport,names

    def prepare(self, base, local, cloud, transport):
        w=wb();project=self.project;c=w.config(project);baseline=w.baseline_path(project)
        changed=sorted({p for p in base.keys()|local.keys() if base.get(p)!=local.get(p)}|set(cloud['changes']))
        remote = {**base, **cloud['changes']}
        remote = {p:v for p,v in remote.items() if v is not None}
        universe = base.keys() | local.keys() | remote.keys()
        groups = {}
        for name in universe if changed else ():
            for parent in Path(name).parents:
                if parent.as_posix() in universe:
                    groups.setdefault(parent.as_posix(),set()).add(name)
        blocked = set(cloud.get('protected_dirs', []))
        blocked.update(n for n in cloud['changes'] if cloud['changes'][n] is not None
                       and sync_runtime.unmanaged_directory(Path(c['workspace']), n, local))
        for parent,children in groups.items():
            paths = children | {parent}
            different_shapes = (parent in local and any(n in remote for n in children)
                                or parent in remote and any(n in local for n in children))
            if different_shapes and all(any(side.get(n)!=base.get(n) for n in paths) for side in (local,remote)):
                blocked.update(paths)
            if parent in blocked:blocked.update(children)
        old=merge.current(project);old_root=old_plan=None
        if old:
            with suppress(ValueError):old_root,old_plan=merge.load(project,old['id'])
        signature=hashlib.sha256(json.dumps([(p,base.get(p),local.get(p),remote.get(p),p in blocked) for p in changed]).encode()).hexdigest()
        if old_plan and old_plan.get('automatic') and old_plan.get('signature')==signature and old_plan['status']=='review':
            return old_root,old_plan
        root=w.runtime_folder(project)/'sync-plans'/('m_'+uuid.uuid4().hex[:24])
        for side in ('base','local','cloud','result'):(root/side).mkdir(parents=True)
        rows=[]
        previous_rows={r['path']:r for r in (old_plan or {}).get('files',[])}
        for name in changed:
            cloud_value=cloud['changes'].get(name,base.get(name))
            copy_version(baseline,root/'base',name,base.get(name))
            source=Path(c['workspace'])
            if local.get(name) is not None and not (source/name).exists() and self.local_paths.get(name)==baseline/name:source=baseline
            copy_version(source,root/'local',name,local.get(name))
            copy_version(transport/'incoming' if name in cloud['changes'] else baseline,root/'cloud',name,cloud_value)
            row={'path':name,'base':base.get(name),'local':local.get(name),'cloud':cloud_value,
                 'local_changed':local.get(name)!=base.get(name),'cloud_changed':cloud_value!=base.get(name)}
            if name in blocked:
                row.update(resolved=False,conflicted=True,resolution='structure',result=None)
                rows.append(row)
                continue
            decide(root,row)
            previous=previous_rows.get(name)
            if previous and previous['resolved'] and previous['resolution'] in ('manual','local','cloud','delete') and all(previous[k]==row[k] for k in ('base','local','cloud')):
                merge.copy_file(old_root/'result',root/'result',name)
                row.update(resolved=True,resolution=previous['resolution'],result=merge.stamp(root/'result',name))
            rows.append(row)
        plan={'id':root.name,'status':'review','created_at':w.now(),'automatic':True,'signature':signature,
              'bidirectional':True,'files':rows,'baseline':base,'workspace':c['workspace'],
              'host':c['host'],'remote_root':w.state(project)['remote_root'],'git':{},
              'local_permissions':'windows-user' if bridge.filesystem_permissions(c['workspace'])[0] else 'posix-user'}
        merge.publish(project,root,plan)
        # Keep only the current conflict inputs and a pending transaction. History
        # retains summaries rather than accumulating full project snapshots.
        if old_root and old_plan.get('automatic') and not (w.folder(project)/'sync-transaction.json').exists():
            shutil.rmtree(old_root,ignore_errors=True)
        return root,plan

    def publish(self, root, plan, transport, names, lease):
        w=wb();project=self.project;workspace=Path(w.config(project)['workspace']);baseline=w.baseline_path(project)
        journal=w.folder(project)/'sync-transaction.json'
        saved=w.read(journal)
        rows=saved['files'] if saved else [r for r in plan['files'] if r['resolved']]
        if not rows:return
        rows=sorted(rows,key=lambda r:(r['result'] is not None,-r['path'].count('/') if r['result'] is None else 0,r['path']))
        operation=saved or {'id':uuid.uuid4().hex,'plan':plan['id'],'files':rows,'stage':'prepared','at':w.now()}
        bridge.save(journal,operation)
        def local_version(row):
            actual=merge.workspace_stamp(workspace,row['path'],row['local'])
            if (actual is None and row['path']=='CLAUDE.md' and (workspace/'AGENTS.md').is_file() and
                    (baseline/'CLAUDE.md').is_file() and (baseline/'CLAUDE.md').read_bytes()==b'@AGENTS.md\n'):
                return merge.stamp(baseline,'CLAUDE.md')
            return actual
        def check_local(row):
            if local_version(row) not in (row['local'],row['result']):
                raise ValueError('本地出现新修改，重新合并：'+row['path'])
        if operation['stage']!='both_applied':
            for row in rows:
                check_local(row)
                if row['cloud']!=row['result']:copy_version(root/'result',transport/'outgoing',row['path'],row['result'],cache=True)
            if any(r['cloud']!=r['result'] and r['result'] is not None for r in rows):
                mutagen_backend.flush(names[0],revision=hashlib.sha256(json.dumps([(r['path'],r['result']) for r in rows]).encode()).hexdigest())
            self.call('apply',lease=lease,files=rows)
            for row in rows:
                check_local(row)
                if merge.workspace_stamp(workspace,row['path'],row['local'])!=row['result']:
                    copy_version(root/'result',workspace,row['path'],row['result'],before_write=lambda:check_local(row))
            bridge.user_file_permissions(workspace,[(merge.target(workspace,r['path']),bool(r['result'] and r['result'].endswith(':x'))) for r in rows if r['result'] is not None])
            for row in rows:
                if merge.workspace_stamp(workspace,row['path'],row['result'])!=row['result']:
                    raise ValueError('本地文件写回后又有修改，重新合并：'+row['path'])
            operation['stage']='both_applied';bridge.save(journal,operation)
        # An interrupted baseline acknowledgment resumes only this block. Later
        # edits in either working tree are never overwritten during recovery.
        for row in rows:
            if merge.stamp(baseline,row['path']) not in (row['base'],row['result']):
                raise ValueError('共同版本发生变化，需要重新核对：'+row['path'])
            copy_version(root/'result',baseline,row['path'],row['result'])
        self.call('receipt',lease=lease,files=rows)
        self.common_version=None
        history=status(project).get('history',[])
        if not any(r['id']==operation['id'] for r in history):
            history.insert(0,{'id':operation['id'],'at':w.now(),'files':[{'path':r['path'],'direction':
                '合并' if r['local_changed'] and r['cloud_changed'] else '上传' if r['local_changed'] else '下载'} for r in rows]})
        update(project,history=history[:50],last_synced_at=w.now())
        applied={r['path'] for r in rows}
        plan['files']=[r for r in plan['files'] if r['path'] not in applied]
        plan['signature']=None
        if not plan['files']:plan['status']='applied'
        merge.publish(project,root,plan)
        journal.unlink(missing_ok=True)

    def recover(self, transport, names, lease):
        saved=wb().read(wb().folder(self.project)/'sync-transaction.json')
        if saved:
            root,plan=merge.load(self.project,saved['plan'])
            self.publish(root,plan,transport,names,lease)

    def align_git(self, history, side, lease):
        w = wb()
        config = w.config(self.project)
        repo = Path(config['workspace'])
        baseline = w.baseline_path(self.project).resolve()
        source = history['cloud' if side=='local' else 'local']
        dest = history[side]
        target = source['head']
        # Keep later edits only when both working trees match the acknowledged
        # baseline and that baseline differs from the destination's old commit.
        versions = {}
        if target and dest.get('head') and not (w.folder(self.project)/'sync-transaction.json').exists():
            dirty = set(git_history.run(repo,'diff','--no-renames','--name-only','-z',target,'--').stdout.split(b'\0'))
            before = git_history.tree_entries(repo,dest['head'])
            after = git_history.tree_entries(repo,target)
            for raw in git_history.changed_paths(repo,dest['head'],target):
                old,new = before.get(raw),after.get(raw)
                # Git diff ignores a file recreated after a committed removal.
                if new is not None and raw not in dirty:
                    continue
                if any(entry is not None and entry[0] not in (b'100644',b'100755') for entry in (old,new)):
                    continue
                name = os.fsdecode(raw)
                version = git_history.worktree_version(baseline,name)
                if version is None and (old is None or new is None or not sync_runtime.in_scope(name,config)
                                        or not git_history.worktree_matches(baseline,name,None)):
                    continue
                previous = None
                if old is not None:
                    blob = git_history.run(repo,'cat-file','blob',old[1].decode()).stdout
                    previous = hashlib.sha256(blob).hexdigest() + (':x' if old[0]==b'100755' else ':-')
                if version != previous:
                    versions[name] = version
            versions = git_history.matching_worktree_versions(repo,versions)
        if side=='cloud':
            return self.call('git',lease=lease,action='align',expected=dest,target=target,shared_versions=versions)
        if versions:
            versions = self.call('git_versions',lease=lease,versions=versions)
        return git_history.action(repo,'align',dest,target,shared_versions=versions)

    def follow_secondary_branches(self, history, lease):
        w = wb()
        repo = w.config(self.project)['workspace']
        cache = w.runtime_folder(self.project) / 'history.git'
        local, cloud = history['local_branches'], history['cloud_branches']
        main = {history['local'].get('branch'), history['cloud'].get('branch')}
        results = []
        for branch in sorted((local.keys() & cloud.keys()) - main):
            left, right = local[branch], cloud[branch]
            if left == right:
                continue
            counts = git_history.output(cache, 'rev-list', '--left-right', '--count', left + '...' + right).split()
            if counts[0] != '0' and counts[1] != '0':
                results.append({'branch': branch, 'phase': 'diverged', 'text': '两端有各自的提交，需手动合并'})
                continue
            side, expected, target = ('cloud', right, left) if counts[1] == '0' else ('local', left, right)
            values = {'ref': 'refs/heads/' + branch, 'expected': expected, 'target': target}
            label = '云端' if side == 'cloud' else '本机'
            result = {'branch': branch, 'side': side}
            try:
                if side == 'cloud':
                    self.call('git_follow_branch', lease=lease, **values)
                else:
                    git_history.follow_branch(repo, **values)
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                result.update(phase='waiting', text=label + '未快进 · ' + str(error))
            else:
                history[side]['refs'][values['ref']] = target
                result.update(phase='synced', text=label + '已快进到 ' + target[:8])
            results.append(result)
        return results

    def follow_git(self, cloud, lease=None, local=None, unresolved=()):
        project=self.project;w=wb()
        if local is None:local=git_history.describe(w.config(project)['workspace'])
        key=json.dumps([local,cloud,status(project).get('last_synced_at'),
                        w.config(project).get('auto_git',True),sorted(unresolved)],sort_keys=True)
        if self.history_key==key and (not self.branch_retry_at or time.monotonic()<self.branch_retry_at):return
        if lease is None and self.git_preview_key==key:return
        if not local.get('available') or not cloud.get('available'):
            update(project,git={'phase':'unavailable','text':'未检测到两端 Git 仓库'});self.history_key=key;return
        if not w.config(project).get('auto_git',True):
            update(project, git={'phase': 'paused', 'text': 'Git 提交自动同步已暂停，可手动处理'})
            self.history_key=key
            return
        history=git_history.prepare(project,cloud)
        if not history.get('ready'):raise ValueError(history.get('error','Git 历史暂未就绪'))
        detail={k:history[k] for k in ('relation','local_ahead','cloud_ahead')}
        branches=[]
        def report(phase,text,**relation):
            if phase=='synced' and any(row['phase']!='synced' for row in branches):phase='attention'
            update(project,git={**detail,**relation,'phase':phase,'text':text,'branches':branches})
        if lease is None:
            relation=history['relation']
            if not local.get('branch') or local.get('branch')!=cloud.get('branch'):report('attention','两端当前分支不同，请手动选择合入方向')
            elif relation in ('diverged','unrelated'):report('attention','两端历史已分叉，需要手动合并' if relation=='diverged' else '两端没有共同祖先，需要手动合并独立历史')
            else:report('waiting_idle','两端提交一致，空闲后核对完整历史' if relation=='equal' else ('本地' if relation=='local_ahead' else '云端')+'提交领先，等待当前回复结束后安全同步')
            self.git_preview_key=key;return
        history=git_history.exchange(project,history)
        if local.get('operation') or cloud.get('operation'):
            report('attention','Git 操作尚未完成，请完成或中止后继续同步提交');self.history_key=key;return
        branches=self.follow_secondary_branches(history,lease)
        self.branch_retry_at=time.monotonic()+20 if any(row['phase']=='waiting' for row in branches) else 0
        if not local.get('branch') or local.get('branch')!=cloud.get('branch'):
            report('attention','两端当前分支不同；请查看提交差异并选择合入哪一端');self.history_key=key;return
        if local.get('head')==cloud.get('head'):
            report('synced','两端当前提交一致，分支及标签历史已交换');self.history_key=key;return
        relation=history['relation']
        if relation not in ('cloud_ahead','local_ahead'):
            report('attention','两端历史已分叉，需要手动选择合并方向' if relation=='diverged' else
                   '两端没有共同祖先，需要手动合并独立历史' if relation=='unrelated' else '一端尚无提交，请手动初始化提交记录')
            self.history_key=key;return
        side='local' if relation=='cloud_ahead' else 'cloud'
        if unresolved:
            source=history['cloud' if side=='local' else 'local']
            destination=history[side]
            changed=git_history.changed_paths(w.config(project)['workspace'],destination['head'],source['head'])
            blocked=set(unresolved).intersection(os.fsdecode(path) for path in changed)
            if blocked:
                report('waiting_files',f'{len(blocked)} 个文件冲突影响待同步提交，处理后自动推进 Git 历史')
                self.history_key=key
                return
        try:
            result=self.align_git(history,side,lease)
            if not result.get('ok'):raise ValueError(result.get('error','Git 分支未推进'))
            report('synced',('本地已跟随云端提交' if side=='local' else '云端已跟随本地提交')+' · '+result['state']['head'][:8],
                   relation='equal',local_ahead=0,cloud_ahead=0)
        except (ValueError,RuntimeError) as error:
            # Recheck transient file and index changes even when refs and the
            # boolean dirty flag remain unchanged.
            self.branch_retry_at=time.monotonic()+20
            report('attention',('本地' if side=='local' else '云端')+'：'+str(error)+'；可查看提交差异并手动处理')
        self.history_key=key

    def waiting_messages(self):
        w = wb()
        waiting = []
        for route in w.sessions.runtimes(self.project):
            for path in (w.folder(route) / 'outbox').glob('*.json'):
                item = w.read(path, {})
                if item.get('sync_before'):
                    if item.get('sync_before_explicit') is False:
                        self.release_messages([(route, path)])
                    else:
                        waiting.append((route, path))
        return waiting

    def release_messages(self, waiting):
        w = wb()
        with w.LOCK:
            for route, path in waiting:
                item = w.read(path, {})
                if item.get('sync_before'):
                    item.update(sync_before=False, synced_at=w.now())
                    bridge.save(path, item)
                    w.WATCH_EVENTS.setdefault(route, threading.Event()).set()

    def migrate_idle_workers(self, gate):
        """Install the guard at a native idle boundary, keeping session identity."""
        w=wb()
        lane=Path(gate['runtime']).name
        route=self.project if lane=='control' else lane
        if route not in w.sessions.runtimes(self.project):raise ValueError('未知的项目会话路径')
        result=self.call('reload',route=w.state(route).get('control_id'),system_prompt=w.config(route)['system_prompt'])
        if result.get('busy'):return False
        if result.get('reload'):
            expected=result['state']['generation']
            w.update_state(route,phase='quota_paused' if w.state(route).get('quota_wait') else 'idle',cli_alive=True,
                native=result['native'],expected_native_generation=expected)
            w.ensure_watch(route)
        return True

    @staticmethod
    def pending_row(row):
        fields=('path','local_changed','cloud_changed','resolved','resolution')
        item={k:row[k] for k in fields}
        if row['local_changed']:
            item['local_status']='added' if row['base'] is None else 'deleted' if row['local'] is None else 'modified'
        return item

    def cycle(self):
        project=self.project;w=wb()
        if not w.state(project).get('prepared'):return
        # Release messages held by the old implicit pre-send sync rule. An
        # explicit request to synchronize first retains its file-version barrier.
        waiting = self.waiting_messages()
        if not enabled(project):
            update(project,phase='paused',automatic=False);return
        # Legacy user-started operations finish before this coordinator takes over.
        import sync_tasks
        if any(w.read(p,{}).get('status') in sync_tasks.ACTIVE for p in (w.runtime_folder(project)/'sync-tasks').glob('t_*/status.json')):return
        with merge.locked(project):
            journal=w.read(w.folder(project)/'sync-transaction.json')
            if journal:
                # Recover acknowledged writes before resetting the remote receipt.
                info=self.call('inspect',config={k:w.config(project)[k] for k in ('include_paths','data_paths','reference_files')})
                transport,names=mutagen_backend.sessions(project,info['cache'])
                gate=self.call('begin',files_only=True)
                if gate.get('busy'):update(project,phase='waiting_publish',automatic=True);return
                try:self.recover(transport,names,gate['lease'])
                except ValueError as error:
                    journal['superseded_at']=w.now();journal['reason']=str(error)
                    bridge.save(w.runtime_folder(project)/'sync-plans'/journal['plan']/'superseded.json',journal)
                    (w.folder(project)/'sync-transaction.json').unlink(missing_ok=True)
                    self.common_version=None
                finally:self.call('end',lease=gate['lease'])
            base,local,cloud,transport,names=self.scan()
            local_git=git_history.describe(w.config(project)['workspace'])
            operations=[label+' '+value['operation'] for label,value in (('本地',local_git),('云端',cloud['git_state'])) if value.get('operation')]
            if operations:
                update(project,phase='git_operation',git={'phase':'attention','text':'、'.join(operations)+' 尚未完成；完成或中止后自动恢复文件与提交同步'},error=None)
                return
            root,plan=self.prepare(base,local,cloud,transport)
            pending=[self.pending_row(r) for r in plan['files']]
            conflicts=sum(not r['resolved'] for r in plan['files'])
            update(project,pending=pending,conflicts=conflicts,plan=plan['id'],automatic=True,error=None)
            gate=self.call('begin',files_only=True)
            if gate.get('busy'):
                update(project,phase='waiting_publish',needs_reload=False)
                return
            try:
                if any(r['resolved'] for r in plan['files']):
                    update(project,phase='syncing',uploads=sum(r['cloud']!=r['result'] for r in plan['files'] if r['resolved']),
                           downloads=sum(r['local']!=r['result'] for r in plan['files'] if r['resolved']))
                    self.publish(root,plan,transport,names,gate['lease'])
                remaining=[self.pending_row(r) for r in plan['files']]
                update(project,phase='conflict' if conflicts else 'synced',pending=remaining,conflicts=conflicts,needs_reload=False,error=None,transfer=None)
                if not any(r['local_changed'] for r in plan['files']):self.release_messages(waiting)
            finally:self.call('end',lease=gate['lease'])
            # Only Git branch/index mutations require every native writer idle.
            # Files and waiting messages have already been published/released.
            gate=None
            try:
                gate=self.call('begin')
                unresolved=[r['path'] for r in plan['files'] if not r['resolved']]
                if gate.get('busy'):
                    self.follow_git(cloud['git_state'],local=local_git,unresolved=unresolved)
                    if gate.get('needs_reload'):self.migrate_idle_workers(gate)
                else:self.follow_git(cloud['git_state'],gate['lease'],local=local_git,unresolved=unresolved)
            except (OSError,ValueError,RuntimeError,subprocess.SubprocessError) as error:
                update(project,git={'phase':'attention','text':str(error)})
            finally:
                if gate and not gate.get('busy'):self.call('end',lease=gate['lease'])

    def run(self):
        failures = idle = 0
        while not wb().live.STOPPING.is_set():
            self.wake.clear()
            try:
                self.cycle();failures=0
                current = status(self.project)
                if current.get('phase') == 'synced' and not current.get('pending'):
                    idle = min(6, idle + 1)
                else:
                    idle = 0
                # Consume heartbeat frames, keeping the control stream bounded.
                if self.channel:
                    while self.channel.next(timeout=0) is not None:pass
            except mutagen_backend.TransferPending as pending:
                failures=0
                phase='conflict' if any(not r['resolved'] for r in status(self.project).get('pending',[])) else 'syncing'
                update(self.project,phase=phase,error=None,transfer=pending.progress)
            except (OSError,RuntimeError,ValueError,subprocess.SubprocessError) as error:
                failures+=1;self.close()
                update(self.project,phase='disconnected' if isinstance(error,(OSError,subprocess.SubprocessError)) else 'retrying',
                       error=str(error),retry_at=time.time()+min(30,2**min(failures,5)))
            except Exception as error:
                self.close()
                update(self.project,phase='retrying',error=f'同步线程异常退出：{error}')
                return
            if failures or self.wake.wait(0):
                idle = 0
            self.wake.wait(min(30,2**min(failures,5)) if failures else 3 + idle)
        self.close()


@contextmanager
def git_guard(project):
    """Use the existing publication lease for explicit branch mutations."""
    controller=Coordinator(project);gate=None
    try:
        gate=controller.call('begin')
        if gate.get('busy'):raise ValueError('Claude 或后台任务正在使用项目，请在本次回复结束后重试 Git 操作；当前会话继续运行')
        yield controller,gate['lease']
    finally:
        try:
            if gate and not gate.get('busy'):controller.call('end',lease=gate['lease'])
        finally:controller.close()


def wake(project, signal=True):
    project=project_id(project)
    key=str(wb().folder(project).absolute())
    with CONTROLLER_LOCK:
        controller=CONTROLLERS.get(key)
        if controller is None or not controller.thread.is_alive():
            controller=CONTROLLERS[key]=Coordinator(project)
            controller.thread=threading.Thread(target=controller.run,name='sync-'+project,daemon=True);controller.thread.start()
        if signal:controller.wake.set()
    return controller


def start_monitor():
    def monitor():
        while not wb().live.STOPPING.is_set():
            for project in wb().projects():
                if wb().state(project['id']).get('prepared'):wake(project['id'],signal=False)
            wb().live.STOPPING.wait(3)
    threading.Thread(target=monitor,name='project-sync-monitor',daemon=True).start()


def confirm(project, plan_id, revision, path, choice, content=None, executable=False):
    result=merge.resolve(project_id(project),plan_id,revision,path,choice,content,executable)
    wake(project)
    return result
