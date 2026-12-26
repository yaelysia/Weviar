"""Native Git history exchange and explicitly requested branch operations."""
import hashlib
import json
from contextlib import contextmanager
import os
from pathlib import Path
import re
import shlex
import subprocess
import zlib


def run(repo, *args, check=True, ssh=None, env=None, data=None):
    command = ['git', '--no-pager', '-C', str(repo), '-c', 'color.ui=false']
    if ssh:command += ['-c', 'core.sshCommand=' + shlex.join([*ssh, '-C'])]
    result = subprocess.run(command + list(args), input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env={**os.environ, 'GIT_TERMINAL_PROMPT':'0', **(env or {})})
    if check and result.returncode:
        raise RuntimeError(result.stderr.decode(errors='replace').strip() or result.stdout.decode(errors='replace').strip() or 'Git 执行失败')
    return result


def output(repo, *args):
    return run(repo, *args).stdout.decode(errors='replace').removesuffix('\n')


def describe(repo):
    repo = Path(repo)
    top = run(repo, 'rev-parse', '--show-toplevel', '--absolute-git-dir', '--show-object-format', check=False)
    if top.returncode:
        if (repo/'.git').exists():
            return {'available':False, 'reason':top.stderr.decode(errors='replace').strip(), 'blocked':True}
        return {'available':False, 'reason':'此目录尚未初始化 Git', 'nested':False}
    root, git_path, object_format = os.fsdecode(top.stdout).removesuffix('\n').rsplit('\n',2)
    if Path(root).resolve() != repo.resolve():
        return {'available':False, 'reason':'所选项目是另一 Git 仓库的子目录，请选择仓库根目录', 'nested':True}
    gitdir = Path(git_path)
    marker = gitdir / 'workbench-align.json'
    if marker.is_file():
        with alignment_guard(gitdir) as acquired:
            if acquired and marker.is_file():
                recover_alignment(repo, marker)
    # One NUL-delimited snapshot covers HEAD, branch, index/worktree flags
    # and conflicts. Renames carry a second record with the original path.
    records = iter(run(repo,'status','--porcelain=v2','--branch','-z','--untracked-files=normal').stdout.split(b'\0'))
    head = branch = None
    dirty = staged = False
    conflicts = []
    for record in records:
        if record.startswith(b'# branch.oid '):
            if not record.endswith(b'(initial)'):
                head = record[13:].decode()
        elif record.startswith(b'# branch.head '):
            if not record.endswith(b'(detached)'):
                branch = record[14:].decode(errors='replace')
        elif record and not record.startswith(b'#'):
            dirty = True
            if record[:1] == b'u':
                conflicts.append(record.split(b' ',10)[-1].decode(errors='replace'))
                staged = True
            elif record[:1] in (b'1',b'2'):
                staged |= record[2:3] != b'.'
                if record[:1] == b'2':
                    next(records)
    prefixes=('refs/heads/','refs/tags/')
    all_refs=dict(line.split(' ',1) for line in output(repo,'for-each-ref','--format=%(refname) %(objectname)',
                  *prefixes,'refs/remotes/workbench-local/','refs/remotes/workbench-cloud/','refs/workbench/').split('\n') if line)
    refs={k:v for k,v in all_refs.items() if k.startswith(prefixes)}
    imports={k:v for k,v in all_refs.items() if k not in refs}
    operation=next((name for name in ('MERGE_HEAD','rebase-merge','rebase-apply','CHERRY_PICK_HEAD','REVERT_HEAD')
                    if (gitdir/name).exists()),None)
    return {'available':True,'head':head,'branch':branch,'refs':refs,'imports':imports,
            'format':object_format,
            'index':hashlib.sha256(run(repo,'ls-files','--stage','-z').stdout).hexdigest(),
            'dirty':dirty, 'staged':staged, 'operation':operation, 'conflicts':conflicts}


def assert_state(repo, expected, index=False):
    current=describe(repo)
    keys=('available','head','branch','refs','operation') + (('index',) if index else ())
    if any(current.get(k)!=expected.get(k) for k in keys):
        raise ValueError('Git 状态在预览后发生变化，请重新扫描；未覆盖当前分支或暂存区')
    return current


def ref_map(state):
    if not state.get('available'):return {}
    refs=dict(state['refs'])
    if state.get('head'):refs['HEAD']=state['head']
    return refs


def cache_refs(cache, side):
    prefix='refs/workbench/'+side+'/'
    return {line.split(' ',1)[0][len(prefix):]:line.split(' ',1)[1]
            for line in output(cache,'for-each-ref','--format=%(refname) %(objectname)',prefix).split('\n') if line}


def fetch_side(cache, source, side, state, ssh=None):
    expected=ref_map(state)
    if cache_refs(cache,side)==expected:return
    prefix='refs/workbench/'+side+'/'
    if not state.get('head'):run(cache,'update-ref','-d',prefix+'HEAD')
    specs=['+refs/heads/*:'+prefix+'refs/heads/*', '+refs/tags/*:'+prefix+'refs/tags/*']
    if state.get('head'):specs.append('+HEAD:'+prefix+'HEAD')
    if not expected:
        for ref in cache_refs(cache,side):run(cache,'update-ref','-d',prefix+ref)
        return
    run(cache,'fetch','--atomic','--no-tags','--no-write-fetch-head','--prune',source,*specs,ssh=ssh)
    if cache_refs(cache,side)!=expected:
        raise ValueError(('本机' if side=='local' else '云端')+' Git 引用在扫描时发生变化，请重新扫描')


def commits(cache, head, other, offset=0, limit=20):
    if not head:return []
    revision=other+'..'+head if other else head
    raw=run(cache,'log','-z','--format=%H%x00%an%x00%aI%x00%s','--skip='+str(offset),'-n',str(limit),revision,'--').stdout
    fields=raw.decode(errors='replace').split('\0')
    return [dict(zip(('oid','author','date','subject'),fields[i:i+4])) for i in range(0,len(fields)-3,4)]


def comparison(cache, local, cloud):
    a,b=local.get('head'),cloud.get('head')
    if not a or not b:
        relation='cloud_only' if b else 'local_only' if a else 'empty'
        ahead=int(output(cache,'rev-list','--count',a)) if a else 0
        behind=int(output(cache,'rev-list','--count',b)) if b else 0
    else:
        ahead,behind=map(int,output(cache,'rev-list','--left-right','--count',a+'...'+b).split())
        base=run(cache,'merge-base',a,b,check=False)
        relation='equal' if a==b else 'cloud_ahead' if ahead==0 else 'local_ahead' if behind==0 else 'diverged' if base.returncode==0 else 'unrelated'
    tags_a={k:v for k,v in local.get('refs',{}).items() if k.startswith('refs/tags/')}
    tags_b={k:v for k,v in cloud.get('refs',{}).items() if k.startswith('refs/tags/')}
    return {'relation':relation,'local_ahead':ahead,'cloud_ahead':behind,
            'local_commits':commits(cache,a,b),'cloud_commits':commits(cache,b,a),
            'tag_conflicts':[k[10:] for k in sorted(tags_a.keys() & tags_b.keys()) if tags_a[k]!=tags_b[k]],
            'local_branches':{k[11:]:v for k,v in local.get('refs',{}).items() if k.startswith('refs/heads/')},
            'cloud_branches':{k[11:]:v for k,v in cloud.get('refs',{}).items() if k.startswith('refs/heads/')}}


def prepare(project, cloud):
    import workbench as w
    import bridge
    local=describe(w.config(project)['workspace'])
    result={'local':local,'cloud':cloud,'exchanged':False,'ready':False}
    blocked=next((s for s in (local,cloud) if s.get('nested') or s.get('blocked')),None)
    if blocked:return {**result,'reason':blocked['reason']}
    available=[s for s in (local,cloud) if s.get('available')]
    if not available:return {**result,'reason':'两端均未检测到 Git 仓库；文件同步可正常使用'}
    if len({s['format'] for s in available})!=1:return {**result,'reason':'两端 Git 对象格式不同，无法直接交换历史'}
    try:
        cache=w.runtime_folder(project)/'history.git'
        if not cache.exists():
            subprocess.run(['git','init','--bare','--object-format='+available[0]['format'],str(cache)],check=True,capture_output=True)
        elif output(cache,'rev-parse','--show-object-format')!=available[0]['format']:
            raise ValueError('Git 同步缓存的对象格式已变化')
        c=w.config(project)
        fetch_side(cache,c['workspace'],'local',local)
        fetch_side(cache,c['host']+':'+w.state(project)['remote_root']+'/project','cloud',cloud,bridge.SSH)
        return {**result,**comparison(cache,local,cloud),'ready':True,
                'exchanged':imports_match(cloud,local,'cloud') and imports_match(local,cloud,'local')}
    except (RuntimeError,ValueError,OSError,subprocess.SubprocessError) as error:
        return {**result,'error':str(error),'reason':'Git 历史预览失败，可重新扫描；文件预览仍保留'}


def import_destination(ref,side):
    if ref.startswith('refs/heads/'):return 'refs/remotes/workbench-'+side+'/'+ref[11:]
    if ref.startswith('refs/tags/'):return 'refs/workbench/'+side+'-tags/'+ref[10:]
    return 'refs/workbench/'+side+'-HEAD'


def imports_match(source,target,side):
    for ref,oid in ref_map(source).items():
        if ref.startswith('refs/tags/') and target.get('refs',{}).get(ref)==oid:continue
        if target.get('imports',{}).get(import_destination(ref,side))!=oid:return False
        if ref.startswith('refs/tags/') and ref not in target.get('refs',{}):return False
    return True


def import_specs(state, target, side):
    specs=[];prefix='refs/workbench/'+side+'/'
    for ref in ref_map(state):
        if ref.startswith('refs/heads/'):
            specs.append('+'+prefix+ref+':refs/remotes/workbench-'+side+'/'+ref[11:])
        elif ref.startswith('refs/tags/'):
            specs.append('+'+prefix+ref+':refs/workbench/'+side+'-tags/'+ref[10:])
            if ref not in target.get('refs',{}):specs.append(prefix+ref+':'+ref)
        elif ref=='HEAD':specs.append('+'+prefix+ref+':refs/workbench/'+side+'-HEAD')
    return specs


def check_import_refs(repo, refs):
    prefixes = ('refs/remotes/workbench-local/', 'refs/remotes/workbench-cloud/', 'refs/workbench/', 'refs/tags/')
    for ref in refs:
        if not isinstance(ref,str) or not ref.startswith(prefixes):
            raise ValueError('无效的 Git 历史目标引用')
    refs = list(dict.fromkeys(refs))
    if not refs:
        return
    known = {}
    if len(refs) > 1:
        raw = run(repo, 'for-each-ref', '--format=%(refname)%00%(symref)', *prefixes).stdout
        known = {os.fsdecode(name): bool(target) for line in raw.splitlines()
                 for name, target in [line.split(b'\0', 1)]}
    for ref in refs:
        # for-each-ref omits dangling symbolic refs. An absent row is not proof
        # that this destination is safe, including when importing a new ref.
        symbolic = known.get(ref)
        if symbolic is None:
            symbolic = run(repo, 'symbolic-ref', '--quiet', ref, check=False).returncode == 0
        if symbolic:
            raise ValueError('Git 历史目标 '+ref+' 是符号引用，未更新；请检查它指向的分支')


def exchange(project, history):
    import workbench as w
    import bridge
    if not history.get('ready'):return history
    c=w.config(project);cache=w.runtime_folder(project)/'history.git'
    local=assert_state(c['workspace'],history['local'])
    cloud=w.rpc(project,'git_sync_action',action='check',expected=history['cloud'])['state']
    # Keep the fetched inputs fixed even when importing tags extends the actual
    # repositories' refs. A second exchange of this preview uses the same cache.
    sources=history.get('sources') or {side:{k:history[side][k] for k in ('available','head','refs') if k in history[side]} for side in ('local','cloud')}
    if not local.get('available'):
        run(c['workspace'],'init','--object-format='+cloud['format']);local=describe(c['workspace'])
    if not cloud.get('available'):
        cloud=w.rpc(project,'git_sync_action',action='init',expected=cloud,object_format=local['format'])['state']
    local_specs=[] if imports_match(sources['cloud'],local,'cloud') else import_specs(sources['cloud'],local,'cloud')
    cloud_specs=[] if imports_match(sources['local'],cloud,'local') else import_specs(sources['local'],cloud,'local')
    check_import_refs(c['workspace'],[s.split(':',1)[1] for s in local_specs])
    if cloud_specs:
        w.rpc(project,'git_sync_action',action='check',expected=cloud,import_refs=[s.split(':',1)[1] for s in cloud_specs])
    if local_specs:run(c['workspace'],'fetch','--atomic','--no-tags','--no-write-fetch-head',str(cache),*local_specs)
    if cloud_specs:
        run(cache,'push','--atomic','--porcelain',c['host']+':'+w.state(project)['remote_root']+'/project',*cloud_specs,ssh=bridge.SSH)
    def after_tags(target,source):
        refs=dict(target.get('refs',{}))
        for ref,oid in source.get('refs',{}).items():
            if ref.startswith('refs/tags/'):refs.setdefault(ref,oid)
        return {**target,'refs':refs}
    # Tag imports are expected; a concurrent commit/checkout/ref change is not.
    local_after=assert_state(c['workspace'],after_tags(local,sources['cloud']))
    cloud_after=w.rpc(project,'git_sync_action',action='check',expected=after_tags(cloud,sources['local']))['state']
    return {**history,'sources':sources,'local':local_after,'cloud':cloud_after,'exchanged':True}


def worktree_version(root, name, filemode=True):
    file = root / name
    if not file.resolve().is_relative_to(root) or file.resolve()!=file or not file.is_file():
        return None
    try:
        with file.open('rb') as stream:
            digest = hashlib.sha256()
            for block in iter(lambda: stream.read(1024*1024), b''):
                digest.update(block)
            executable = filemode and os.fstat(stream.fileno()).st_mode & 0o111
            return digest.hexdigest() + (':x' if executable else ':-')
    except FileNotFoundError:
        return None


def matching_worktree_versions(repo, versions):
    root = Path(repo).resolve()
    filemode = run(repo,'config','--type=bool','--get','core.filemode',check=False).stdout.strip()!=b'false'
    return {name:version for name,version in versions.items()
            if worktree_matches(root,name,version,filemode)}


def worktree_matches(root, name, version, filemode=True):
    if version is None:
        file = root / name
        return file.is_relative_to(root) and file.resolve() == file and not os.path.lexists(file)
    return worktree_version(root,name,filemode)==(version if filemode else version[:-1]+'-')


def changed_paths(repo, before, after):
    raw = run(repo,'diff','--ignore-submodules=none','--no-renames','--name-only','-z',before,after,'--').stdout
    return [path for path in raw.split(b'\0') if path]


def worktree_blob_hashes(repo, names):
    # --stdin-paths accepts one Git C-quoted path per line, including embedded
    # newlines and non-UTF-8 names. Git still applies each path's clean filters.
    quoted = []
    for name in names:
        raw = os.fsencode(name).replace(b'\\', b'\\\\').replace(b'"', b'\\"')
        quoted.append(b'"' + raw.replace(b'\n', b'\\n').replace(b'\r', b'\\r') + b'"\n')
    return run(repo, 'hash-object', '--stdin-paths', data=b''.join(quoted)).stdout.splitlines()


def check_synced_files(repo, state, target, shared_versions=None):
    if state.get('operation') or not state.get('head'):
        raise ValueError('当前 Git 状态不能只对齐提交记录，请先完成正在进行的操作')
    if run(repo, 'merge-base', '--is-ancestor', state['head'], target, check=False).returncode:
        raise ValueError('目标不是当前提交的后继，不能只对齐历史；请使用 Git 合并')
    # The raw diff gives the target mode and full object ID for changed paths.
    raw = run(repo, 'diff', '--ignore-submodules=none', '--raw', '--no-abbrev', '--no-renames', '-z', state['head'], target, '--').stdout
    fields = raw.split(b'\0')
    root = Path(repo).resolve()
    filemode = run(repo, 'config', '--type=bool', '--get', 'core.filemode', check=False).stdout.strip() != b'false'
    blobs = {}
    mismatches = {}
    for header, raw_path in zip(fields[0:-1:2], fields[1::2], strict=True):
        _, mode, _, oid, _ = header.split()
        name = os.fsdecode(raw_path)
        file = root / name
        if file.resolve() == file:
            if mode == b'000000' and (not os.path.lexists(file) or (file.is_dir() and not file.is_symlink())):
                continue
            if mode == b'160000' and file.is_dir():
                top = run(file, 'rev-parse', '--show-toplevel', check=False)
                if (top.returncode == 0 and Path(os.fsdecode(top.stdout).removesuffix('\n')).resolve() == file.resolve()
                        and run(file, 'rev-parse', 'HEAD').stdout.strip() == oid
                        and run(file, 'diff', '--quiet', '--ignore-submodules=none', 'HEAD', '--', check=False).returncode == 0):
                    continue
            if mode in (b'100644', b'100755') and file.is_file() and not file.is_symlink():
                info = file.stat()
                if not filemode or bool(info.st_mode & 0o111) == (mode == b'100755'):
                    blobs[name] = oid, info
        mismatches[name] = mode

    if blobs:
        for name, actual in zip(blobs, worktree_blob_hashes(repo, blobs), strict=True):
            expected, before = blobs[name]
            after = (root / name).lstat()
            if (actual == expected and os.path.samestat(before, after)
                    and (before.st_mode, before.st_ctime_ns, before.st_mtime_ns, before.st_size)
                    == (after.st_mode, after.st_ctime_ns, after.st_mtime_ns, after.st_size)):
                del mismatches[name]
    shared_versions = shared_versions or {}
    unresolved = [name for name, mode in mismatches.items()
                  if not (mode in (b'000000', b'100644', b'100755') and name in shared_versions
                          and worktree_matches(root, name, shared_versions[name], filemode))]
    if unresolved:
        raise ValueError('以下文件尚未与目标提交一致，未对齐历史：'+ '、'.join(unresolved[:8])
                         +(' 等 '+str(len(unresolved))+' 个文件' if len(unresolved)>8 else '')+'。请先合并文件，或按 Git 正常提交、暂存改动后处理')
    return len(fields) // 2


def gitlink_locations(repo, expected, target):
    assert_state(repo,expected,index=True)
    before=tree_entries(repo,expected['head']);root=Path(repo).resolve();items=[]
    for raw,entry in tree_entries(repo,target).items():
        if entry[0]!=b'160000' or entry==before.get(raw):continue
        name=os.fsdecode(raw);directory=root/name
        if directory.resolve() != directory:raise ValueError('无效的子模块路径')
        directory.mkdir(parents=True,exist_ok=True)
        top=run(directory,'rev-parse','--show-toplevel',check=False)
        if top.returncode or Path(os.fsdecode(top.stdout).removesuffix('\n')).resolve()!=directory.resolve():run(directory,'init','-q')
        gitdir=output(directory,'rev-parse','--absolute-git-dir');objects=Path(gitdir)/'objects'
        recover_git_objects(Path(gitdir))
        existing={p.relative_to(objects).as_posix():p.stat().st_size for p in objects.glob('*/*') if p.is_file() and not p.is_symlink()}
        import uuid
        staging=Path(gitdir)/('workbench-transfer-'+uuid.uuid4().hex);staging.mkdir()
        items.append({'path':name,'git_dir':gitdir,'staging':str(staging),'existing_objects':existing})
    return {'items':items}


def recover_git_objects(gitdir):
    """Reuse only complete, hash-verified objects from interrupted streams."""
    for stage in gitdir.glob('workbench-transfer-*'):
        if stage.is_symlink() or not stage.is_dir():continue
        for file in stage.glob('*/*'):
            name=file.relative_to(stage).as_posix()
            if file.is_symlink() or not file.is_file():continue
            loose=re.fullmatch(r'([0-9a-f]{2})/([0-9a-f]{38}|[0-9a-f]{62})',name)
            pack=re.fullmatch(r'pack/pack-([0-9a-f]+)\.(pack|idx)',name)
            if not loose and not pack:continue
            expected=''.join(loose.groups()) if loose else pack[1]
            size=len(expected)//2;digest=hashlib.sha1() if size==20 else hashlib.sha256()
            try:
                with file.open('rb') as stream:
                    if loose:
                        decoder=zlib.decompressobj()
                        while chunk:=stream.read(65536):digest.update(decoder.decompress(chunk))
                        valid=decoder.eof and not decoder.unused_data and digest.hexdigest()==expected
                    else:
                        remaining=file.stat().st_size-size
                        while remaining>0:
                            chunk=stream.read(min(65536,remaining))
                            if not chunk:break
                            digest.update(chunk);remaining-=len(chunk)
                        trailer=stream.read(size);valid=remaining==0 and digest.digest()==trailer
                        if pack[2]=='pack':valid=valid and trailer.hex()==expected
                        else:stream.seek(-2*size,2);valid=valid and stream.read(size).hex()==expected
                if valid:
                    destination=gitdir/'objects'/name;destination.parent.mkdir(parents=True,exist_ok=True)
                    if not destination.exists():os.replace(file,destination)
            except (OSError,zlib.error):continue


def update_gitlinks(repo, expected, target, source, staging=None, shallow_roots=None):
    """Explicitly update nested repositories using native Git, retaining dirty files."""
    assert_state(repo,expected,index=True)
    if run(repo,'merge-base','--is-ancestor',expected['head'],target,check=False).returncode:
        raise ValueError('子模块更新要求目标是当前提交的后继')
    before=tree_entries(repo,expected['head']);after=tree_entries(repo,target);updated=[]
    root=Path(repo).resolve()
    for raw,entry in after.items():
        if entry[0]!=b'160000' or before.get(raw)==entry:continue
        name=os.fsdecode(raw);directory=root/name
        if directory.resolve() != directory:raise ValueError('无效的子模块路径')
        old=before.get(raw)
        top=run(directory,'rev-parse','--show-toplevel',check=False) if directory.is_dir() else None
        initialized=(top is not None and top.returncode==0 and Path(os.fsdecode(top.stdout).removesuffix('\n')).resolve()==directory.resolve()
                     and run(directory,'rev-parse','--verify','HEAD',check=False).returncode==0)
        directory.mkdir(parents=True,exist_ok=True)
        if not initialized:run(directory,'init','-q')
        specs=['+'+os.fsdecode(entry[1])+':refs/workbench/data-target']
        if not initialized and old and old[0]==b'160000':specs.append('+'+os.fsdecode(old[1])+':refs/workbench/data-base')
        if source is not None:
            remote=source.rstrip('/')+'/'+name
            run(directory,'fetch','--no-tags','--depth=1','--upload-pack=git -c pack.window=0 -c pack.compression=1 upload-pack',remote,*specs)
        else:
            # Source objects can be shallow. Preserve the same bounded history
            # as a depth-one fetch, without rebuilding a huge transfer pack.
            gitdir=Path(output(directory,'rev-parse','--absolute-git-dir'))
            if staging and name in staging:
                temporary=Path(staging[name])
                if temporary.parent!=gitdir or not temporary.name.startswith('workbench-transfer-'):raise ValueError('无效的对象暂存目录')
                files=sorted(temporary.glob('*/*'),key=lambda p:p.suffix=='.idx')
                for file in files:
                    relative=file.relative_to(temporary)
                    if file.is_symlink() or not re.fullmatch(r'(?:[0-9a-f]{2}/(?:[0-9a-f]{38}|[0-9a-f]{62})|pack/pack-[0-9a-f]+\.(?:pack|idx))',relative.as_posix()):raise ValueError('无效的 Git 对象')
                    destination=gitdir/'objects'/relative;destination.parent.mkdir(parents=True,exist_ok=True);os.replace(file,destination)
                for parent,dirs,files in os.walk(temporary,topdown=False):Path(parent).rmdir()
            shallow=gitdir/'shallow';lock=gitdir/'shallow.lock'
            ids=set(shallow.read_text().splitlines()) if shallow.exists() else set()
            for oid in (shallow_roots or {}).get(name,[]):
                if not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}',oid):raise ValueError('无效的浅层提交标识')
                if run(directory,'cat-file','-e',oid+'^{commit}',check=False).returncode==0:ids.add(oid)
            ids.add(os.fsdecode(entry[1]))
            if not initialized and old:ids.add(os.fsdecode(old[1]))
            with lock.open('x') as stream:stream.write('\n'.join(sorted(ids))+'\n')
            try:os.replace(lock,shallow)
            finally:lock.unlink(missing_ok=True)
        if not initialized:
            if not old or old[0]!=b'160000':raise ValueError('新子模块请先通过原生 Git 初始化：'+name)
            run(directory,'read-tree',os.fsdecode(old[1]))
            run(directory,'update-ref','HEAD',os.fsdecode(old[1]))
        # No --force: native Git refuses to overwrite independently edited data.
        run(directory,'checkout','--no-overwrite-ignore','--detach',os.fsdecode(entry[1]))
        updated.append(name)
    return {'ok':True,'updated':updated,'output':'已按本地已提交版本更新子模块：'+'、'.join(updated)}


def tree_entries(repo, revision, paths=()):
    result={}
    for row in run(repo,'--literal-pathspecs','ls-tree','-r','-z',revision,'--',*paths).stdout.split(b'\0'):
        if row:
            info,path=row.split(b'\t',1)
            mode,kind,oid=info.split()
            result[path]=(mode,oid)
    return result


def aligned_index(repo, state, target):
    """Prepare an index transition, recognizing versions from incoming history."""
    before=tree_entries(repo,state['head']);after=tree_entries(repo,target);index={}
    for row in run(repo,'ls-files','--stage','-z').stdout.split(b'\0'):
        if row:
            info,path=row.split(b'\t',1);mode,oid,stage=info.split()
            if stage!=b'0':raise ValueError('Git 暂存区仍有未解决的合并冲突')
            index[path]=(mode,oid)
    changed={p for p in before.keys()|after.keys() if before.get(p)!=after.get(p)}
    pending={p for p in changed if index.get(p) not in (before.get(p),after.get(p))}
    # A move may have been staged before the incoming commits edited its body.
    removed={entry for p,entry in before.items() if p not in after}
    known={p for p in pending if p not in before and index.get(p) in removed}
    pending-=known
    if pending:
        for commit in output(repo,'rev-list',state['head']+'..'+target).splitlines():
            versions=tree_entries(repo,commit,[os.fsdecode(p) for p in pending])
            found={p for p in pending if index.get(p)==versions.get(p)}
            known|=found;pending-=found
            if not pending:break
    if pending:
        raise ValueError('以下路径有来源历史未包含的独立暂存版本，已保留：'+
                         '、'.join(os.fsdecode(p) for p in sorted(pending)[:8]))
    # Normalize only recognized intermediate versions; Git carries all other
    # staged entries through its native two-tree index merge without a checkout.
    records=[]
    for path in sorted(known):
        mode,oid=after.get(path,(b'0',b'0'*len(target)))
        records.append(mode+b' '+oid+b'\t'+path+b'\0')
    return b''.join(records)


@contextmanager
def alignment_guard(gitdir):
    try:
        import fcntl
    except ModuleNotFoundError:
        import wevia_windows_lock as fcntl
    with (gitdir / 'workbench-align.guard').open('a') as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
        else:
            yield True


def index_digest(path):
    with path.open('rb') as stream:
        digest = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
        return digest.hexdigest()


def recover_alignment(repo, marker):
    record = json.loads(marker.read_text(encoding='utf-8'))
    index = marker.parent / 'index'
    lock = index.with_suffix('.lock')
    head = output(repo, 'rev-parse', 'HEAD')
    ref = run(repo, 'symbolic-ref', '-q', 'HEAD', check=False).stdout.decode().removesuffix('\n')
    current = index_digest(index)
    if head == record['target'] and current == record['candidate']:
        marker.unlink()
        return
    if not (ref == record['ref'] and current == record['original'] and head in (record['source'], record['target'])
            and lock.exists() and lock.stat().st_ino == record['inode'] and index_digest(lock) == record['candidate']):
        raise ValueError('Git 对齐中断后引用或暂存区又有变化，已保留当前状态，请核对 ' + str(marker))
    if head == record['target']:
        os.replace(lock, index)
    else:
        lock.unlink()
    marker.unlink()


def align_history(repo, state, target):
    """Publish HEAD/index under Git's index lock; never change working files."""
    path=Path(output(repo,'rev-parse','--git-path','index'))
    if not path.is_absolute():path=Path(repo)/path
    path = path.absolute()
    with alignment_guard(path.parent) as acquired:
        if not acquired:
            raise ValueError('Git 对齐正在运行，请稍后重试')
        marker = path.parent / 'workbench-align.json'
        if marker.exists():
            recover_alignment(repo, marker)
        return publish_index(repo, state, target, path, marker)


def publish_index(repo, state, target, path, marker):
    lock=path.with_name(path.name+'.lock')
    try:handle=lock.open('xb')
    except FileExistsError:raise ValueError('Git 暂存区正被其他进程使用，请稍后重试') from None
    clear_lock = True
    try:
        with handle:
            assert_state(repo,state,index=True)
            handle.write(path.read_bytes())
        env={'GIT_INDEX_FILE':str(lock)}
        records=aligned_index(repo,state,target)
        if records:run(repo,'update-index','-z','--index-info',env=env,data=records)
        run(repo,'read-tree','-i','-m',state['head'],target,env=env)
        assert_state(repo,state,index=True)
        record = {'source': state['head'], 'target': target,
                  'ref': run(repo, 'symbolic-ref', '-q', 'HEAD', check=False).stdout.decode().removesuffix('\n'),
                  'original': index_digest(path), 'candidate': index_digest(lock), 'inode': lock.stat().st_ino}
        staging = marker.with_suffix('.tmp')
        try:
            staging.write_text(json.dumps(record), encoding='utf-8')
            os.replace(staging, marker)
        finally:
            staging.unlink(missing_ok=True)
        clear_lock = False  # The recovery record now owns the candidate.
        result=run(repo,'update-ref','-m','workbench: align synchronized history','HEAD',target,state['head'],check=False)
        if result.returncode:
            clear_lock = True
            return result
        try:os.replace(lock,path)
        except OSError:
            rollback=run(repo,'update-ref','-m','workbench: restore unpublished index','HEAD',state['head'],target,check=False)
            if rollback.returncode:
                raise RuntimeError('提交记录已推进，但索引发布失败且引用已变化；已保留 '+str(lock)+'，请核对 Git 状态')
            clear_lock = True
            raise
        marker.unlink()
        return result
    finally:
        if clear_lock:
            lock.unlink(missing_ok=True)
            marker.unlink(missing_ok=True)


def follow_branch(repo, ref, expected, target, *, workspace_root=None):
    """Fast-forward a secondary branch, using Git to protect its checkout."""
    repo = Path(repo).resolve()
    if not isinstance(ref, str) or not ref.startswith('refs/heads/') or run(repo, 'check-ref-format', ref, check=False).returncode:
        raise ValueError('无效的分支引用')
    if not all(isinstance(oid, str) and re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', oid) for oid in (expected, target)):
        raise ValueError('无效的分支提交')
    if output(repo, 'show-ref', '--verify', '--hash', ref) != expected:
        raise ValueError('分支提交刚刚发生变化，将重新核对')
    if run(repo, 'merge-base', '--is-ancestor', expected, target, check=False).returncode:
        raise ValueError('分支已分叉，需要手动合并')
    checkout = os.fsdecode(run(repo, 'for-each-ref', '--format=%(worktreepath)', ref).stdout.removesuffix(b'\n'))
    if checkout:
        worktree = Path(checkout)
        if (not worktree.is_absolute() or not worktree.is_dir() or worktree.resolve() != worktree or worktree == repo
                or workspace_root is not None and (not worktree.is_relative_to(workspace_root)
                                                  or worktree.is_relative_to(workspace_root / 'control'))):
            raise ValueError('工作树不可用，或此分支已成为主工作区的当前分支')
        common_dir = ('rev-parse', '--path-format=absolute', '--git-common-dir')
        if Path(output(worktree, *common_dir)).resolve() != Path(output(repo, *common_dir)).resolve():
            raise ValueError('工作树已不属于当前项目仓库')
        state = describe(worktree)
        if state.get('head') != expected or state.get('branch') != ref.removeprefix('refs/heads/'):
            raise ValueError('工作树的分支或提交刚刚发生变化，将重新核对')
        if state['dirty'] or state['operation']:
            raise ValueError('目标工作树有未提交改动或正在执行 Git 操作')
        changed = run(worktree, 'diff-tree', '-r', '--no-commit-id', '--raw', '--no-renames', '-z', expected, target).stdout
        if any(b'160000' in entry.removeprefix(b':').split(b' ', 2)[:2]
               for entry in changed.split(b'\0')[::2] if entry):
            raise ValueError('工作树的子模块版本有变化，需要先核对数据')
        if output(worktree, 'symbolic-ref', 'HEAD') != ref or output(worktree, 'rev-parse', 'HEAD') != expected:
            raise ValueError('工作树的分支或提交刚刚发生变化，将重新核对')
        run(worktree, '-c', 'submodule.recurse=false', 'merge', '--ff-only', '--no-autostash', '--no-overwrite-ignore', target)
    else:
        # Git fetch refuses to write a branch checked out by another worktree.
        run(repo, 'fetch', '--atomic', '--no-tags', '--no-write-fetch-head', '--no-auto-gc', '--no-recurse-submodules',
            '.', target + ':' + ref)
    if output(repo, 'show-ref', '--verify', '--hash', ref) != target:
        raise ValueError('分支在快进后再次发生变化，将重新核对')
    return {'ok': True}


def action(repo, name, expected=None, target=None, allow_unrelated=False, object_format=None, import_refs=None, shared_versions=None):
    if name=='describe':return {'ok':True,'state':describe(repo)}
    if name not in ('check','init','ff','merge','align','continue','abort'):raise ValueError('未知的 Git 操作')
    state=assert_state(repo,expected,index=name not in ('check','init'))
    if name=='check':
        check_import_refs(repo,import_refs or [])
        return {'ok':True,'state':state}
    if name=='init':
        if state.get('nested') or state.get('blocked'):raise ValueError(state['reason'])
        if state.get('available'):return {'ok':True,'state':state}
        if object_format not in ('sha1','sha256'):raise ValueError('无效的 Git 对象格式')
        run(repo,'init','--object-format='+object_format)
        return {'ok':True,'state':describe(repo)}
    if not state.get('available'):raise ValueError('此目录尚未初始化 Git')
    aligned_count=None
    if name in ('ff','merge','align'):
        if not isinstance(target,str) or not re.fullmatch(r'[a-f0-9]{40}|[a-f0-9]{64}',target):raise ValueError('无效的目标提交')
        if name=='align':
            aligned_count=check_synced_files(repo,state,target,shared_versions)
            assert_state(repo,state,index=True)
            result=align_history(repo,state,target)
        else:
            args=['merge','--no-overwrite-ignore','--no-autostash','--ff-only' if name=='ff' else '--no-edit']
            if name=='merge' and allow_unrelated:args.append('--allow-unrelated-histories')
            args.append(target)
    elif name=='continue':
        if state.get('operation')!='MERGE_HEAD':raise ValueError('没有待完成的 Git 合并')
        args=['commit','--no-edit']
    else:
        if state.get('operation')!='MERGE_HEAD':raise ValueError('没有可中止的 Git 合并')
        args=['merge','--abort']
    if name!='align':result=run(repo,*args,check=False)
    after=describe(repo)
    return {'ok':result.returncode==0,'state':after,'returncode':result.returncode,
            'output':('已核对 '+str(aligned_count)+' 个文件的提交或同步版本；只推进当前分支和索引，保留工作文件和独立暂存内容。' if aligned_count is not None and result.returncode==0 else result.stdout.decode(errors='replace')),
            'error':result.stderr.decode(errors='replace') if result.returncode else None,
            'conflicted':after.get('operation')=='MERGE_HEAD' and bool(after.get('conflicts'))}
