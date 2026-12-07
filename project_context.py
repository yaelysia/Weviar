"""Transfer Git objects through a bundle, never machine-specific Git settings."""
from pathlib import Path
import hashlib
import re
import subprocess
import uuid


def export_git(workspace, runtime, known=None, verify=None):
    def git(*args, input=None):
        return subprocess.run(['git','-C',workspace,*args],input=input,capture_output=True,encoding='utf-8',check=True).stdout.removesuffix('\n')
    try:
        root = git('rev-parse','--show-toplevel')
        head = git('rev-parse','--verify','HEAD')
    except subprocess.CalledProcessError:
        return {'git':False,'reason':'项目没有可导出的 Git 提交'},None
    if Path(root).resolve() != Path(workspace).resolve():
        return {'git':False,'reason':'所选文件夹是另一 Git 仓库的子目录'},None
    symbolic = subprocess.run(['git','-C',workspace,'symbolic-ref','--quiet','HEAD'],capture_output=True,encoding='utf-8')
    if symbolic.returncode != 1:
        symbolic.check_returncode()
    branch = symbolic.stdout.removesuffix('\n').removeprefix('refs/heads/') if symbolic.returncode == 0 else None
    refs = git('for-each-ref','--format=%(refname) %(objectname)','refs/heads/','refs/tags/')
    signature=hashlib.sha256((head+'\n'+str(branch)+'\n'+refs).encode()).hexdigest()
    known=known or {}
    tips = dict(row.split(' ', 1) for row in refs.split('\n') if row)
    if known.get('git') and known.get('source_signature')==signature:
        receipt = verify(head, tips) if verify else known
        if receipt.get('git'):
            return {**receipt,'source_signature':signature},None
        known = {}
    bundle = runtime / ('git-' + uuid.uuid4().hex + '.bundle')
    metadata = {'head':head,'branch':branch,'source_signature':signature}
    # Explicit refs preserve branch and tag names that point at the same object.
    revisions = '\n'.join(['HEAD', *tips]) + '\n'
    create = ('bundle', 'create', str(bundle), '--stdin')
    base = known.get('received_head')
    delta = (isinstance(base, str) and re.fullmatch('[0-9a-f]{%d}' % len(head), base) and base != head
             and subprocess.run(['git','-C',workspace,'merge-base','--is-ancestor',base,head],
                                capture_output=True).returncode == 0)
    git(*create, input=revisions + ('^' + base + '\n' if delta else ''))
    advertised = {}
    for row in git('bundle','list-heads',str(bundle)).split('\n'):
        oid, ref = row.split(' ', 1)
        advertised[ref] = oid
    if (advertised.pop('HEAD', None) != head or any(tips.get(ref) != oid for ref, oid in advertised.items())
            or (not delta and advertised != tips)):
        bundle.unlink()
        raise ValueError('项目 Git 引用在打包期间发生变化，请重新同步上下文')
    if delta:
        # Git omits branch/tag tips reachable from the prerequisite. The receiver
        # checks their imported destinations too before accepting a partial pack.
        omitted = {ref: oid for ref, oid in tips.items() if ref not in advertised}
        metadata.update(prerequisite=base, omitted_refs=omitted)
    return metadata, bundle


def restore_snapshot_git(workspace, snapshot, runtime, metadata, bundle=None):
    if not metadata:
        return
    head = metadata['head']
    object_format = metadata.get('format') or ('sha256' if len(head) == 64 else 'sha1')
    cache = runtime / ('git-objects' if object_format == 'sha1' else 'git-objects-' + object_format)
    def git(path,*args):
        return subprocess.run(['git','-C',str(path),*args],capture_output=True,text=True,check=True).stdout.strip()
    if not cache.exists() and (Path(workspace)/'.git').exists() and git(workspace,'rev-parse','--show-object-format') == object_format:
        # Shared Git objects are immutable; each test has its own index/refs and
        # writes any newly created objects into its own .git directory.
        subprocess.run(['git','clone','--bare','--shared',workspace,str(cache)],check=True,capture_output=True)
    elif not cache.exists():
        subprocess.run(['git','init','--bare','--object-format='+object_format,str(cache)],check=True,capture_output=True)
    exists=subprocess.run(['git','-C',str(cache),'cat-file','-e',head+'^{commit}'],capture_output=True).returncode==0
    if not exists:
        if bundle:
            with bundle.open('rb') as source:
                subprocess.run(['git','-C',str(cache),'index-pack','--stdin'],stdin=source,check=True,capture_output=True)
        else:
            git(cache,'fetch',workspace,head)
    git(snapshot,'init','--object-format='+object_format)
    alternates=snapshot/'.git/objects/info/alternates';alternates.write_text(str(cache/'objects')+'\n')
    branch=metadata.get('branch')
    if branch:
        git(snapshot,'check-ref-format','--branch',branch)
        git(snapshot,'symbolic-ref','HEAD','refs/heads/'+branch)
        git(snapshot,'update-ref','HEAD',head)
    else:
        git(snapshot,'update-ref','--no-deref','HEAD',head)
    git(snapshot,'read-tree',head)
