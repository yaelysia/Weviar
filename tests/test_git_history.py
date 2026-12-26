"""Native Git integration in disposable repositories. No SSH, Claude or project tests."""
from pathlib import Path
from contextlib import contextmanager
import json
import shutil
import sys
import subprocess
import threading
import unittest
from unittest.mock import patch
from urllib.request import Request,urlopen

import bridge
import git_history as history
import sync_merge as sync
from tests import test_dashboard as fixtures
import workbench as wb
import project_context
import remote_session
import dashboard as ui
import sync_tasks
import project_sync as ps


class GitHistoryCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        self.local=self.fixture.workspace
        history.run(self.local,'init','-b','master')
        history.run(self.local,'config','user.name','Fixture Author')
        history.run(self.local,'config','user.email','fixture@example.invalid')
        self.base_commit=self.commit(self.local,'base')
        self.cloud=self.fixture.base/'git-cloud'
        subprocess.run(['git','clone','--no-hardlinks',str(self.local),str(self.cloud)],check=True,capture_output=True)
        self.fixture.cloud=self.cloud
        history.run(self.cloud,'config','user.name','Cloud Author')
        history.run(self.cloud,'config','user.email','cloud@example.invalid')
        self.project=self.fixture.project_id
        self.remote=wb.config(self.project)['host']+':'+wb.state(self.project)['remote_root']+'/project'
        self.original_run=history.run
        self.network_fetches=0
        def transport(repo,*args,**values):
            if self.remote in args:
                if 'fetch' in args:self.network_fetches+=1
                args=tuple(str(self.cloud) if arg==self.remote else arg for arg in args)
                values.pop('ssh',None)
            return self.original_run(repo,*args,**values)
        self.transport=patch.object(history,'run',side_effect=transport);self.transport.start()
        self.rpc=patch.object(wb,'rpc',side_effect=self.fixture.capture);self.rpc.start()
        self.transfer=patch.object(bridge,'transfer',side_effect=self.fixture.transfer);self.transfer.start()
        @contextmanager
        def guard(project):
            def call(op,**values):
                values.pop('lease',None)
                if op=='gitlinks_locations':return history.gitlink_locations(self.cloud,values['expected'],values['target'])
                if op=='gitlinks':return history.update_gitlinks(self.cloud,values['expected'],values['target'],values['source'],values.get('staging'),values.get('shallow_roots'))
                if op=='git_versions':return history.matching_worktree_versions(self.cloud,values['versions'])
                return history.action(self.cloud,**{'name':values.pop('action'),**values})
            controller=ps.Coordinator(project)
            controller.call=call
            yield controller,'fixture-lease'
        self.guard=patch.object(ps,'git_guard',guard);self.guard.start()

    def tearDown(self):
        self.guard.stop();self.transfer.stop();self.rpc.stop();self.transport.stop();self.fixture.tearDown()

    def commit(self,repo,message,path=None,content=None):
        if path:
            file=repo/path;file.parent.mkdir(parents=True,exist_ok=True);file.write_text(content)
        history.run(repo,'add','--all');history.run(repo,'commit','--allow-empty','-m',message)
        return history.output(repo,'rev-parse','HEAD')

    def act(self,plan,side,action):
        return sync.git_action(self.project,plan['id'],plan['revision'],side,action)

    def test_describe_combines_idle_checks_and_observes_staged_work(self):
        with patch.object(history,'run',wraps=history.run) as git:
            value = history.describe(self.local)
        self.assertLessEqual(git.call_count,4)
        self.assertEqual(value['head'],self.base_commit)
        (self.local/'stage name').write_text('new')
        history.run(self.local,'add','stage name')
        self.assertTrue(history.describe(self.local)['staged'])
        history.run(self.local,'checkout','-b','feature(detached)')
        self.assertEqual(history.describe(self.local)['branch'],'feature(detached)')
        history.run(self.local,'checkout','--detach')
        self.assertIsNone(history.describe(self.local)['branch'])

    def coordinator(self):
        controller=ps.Coordinator(self.project)
        def call(op,lease=None,**values):
            if op=='git_versions':return history.matching_worktree_versions(self.cloud,values['versions'])
            if op=='git_follow_branch':return history.follow_branch(self.cloud,workspace_root=self.cloud.parent,**values)
            return history.action(self.cloud,**{'name':values.pop('action'),**values})
        controller.call=call
        return controller

    def test_shared_uncommitted_work_survives_auto_alignment_in_either_direction(self):
        for source,destination in ((self.local,self.cloud),(self.cloud,self.local)):
            with self.subTest(source=source):
                target=self.commit(source,'source commit','src/value.txt','committed change\n')
                overlay='already synchronized later edit\n'
                for repo in (source,destination,wb.baseline_path(self.project)):
                    (repo/'src/value.txt').write_text(overlay)
                self.coordinator().follow_git(history.describe(self.cloud),'fixture-lease')
                self.assertEqual(ps.status(self.project)['git']['phase'],'synced')
                self.assertEqual(history.output(destination,'rev-parse','HEAD'),target)
                self.assertEqual((destination/'src/value.txt').read_text(),overlay)
                self.assertFalse(history.describe(destination)['staged'])

    def test_shared_edits_survive_committed_file_addition_and_removal(self):
        added = 'src/added.txt'
        removed = 'src/value.txt'
        (self.local/added).write_text('first committed version\n')
        (self.local/removed).unlink()
        target = self.commit(self.local,'add one file and remove another')
        current = {added:'newer edit to the added file\n',removed:'new content after deletion\n'}
        for repo in (self.local,self.cloud,wb.baseline_path(self.project)):
            for name,content in current.items():(repo/name).write_text(content)
        self.coordinator().follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(ps.status(self.project)['git']['phase'],'synced')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        for name,content in current.items():self.assertEqual((self.cloud/name).read_text(),content)
        self.assertEqual(history.output(self.cloud,'ls-files','--',removed),'')
        self.assertFalse(history.describe(self.cloud)['staged'])

    def test_shared_removal_after_commit_keeps_the_working_file_absent(self):
        name='src/value.txt'
        target=self.commit(self.cloud,'change tracked file',name,'committed change\n')
        for repo in (self.local,self.cloud,wb.baseline_path(self.project)):(repo/name).unlink()
        self.coordinator().follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(ps.status(self.project)['git']['phase'],'synced')
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),target)
        self.assertFalse((self.local/name).exists())
        self.assertFalse(history.describe(self.local)['staged'])

    def test_git_waits_only_for_file_conflicts_that_affect_incoming_commit(self):
        name='src/value.txt'
        target=self.commit(self.local,'front commit',name,'committed change\n')
        (self.cloud/name).write_text('overlapping work\n')
        controller=self.coordinator()
        controller.follow_git(history.describe(self.cloud),'fixture-lease',unresolved=[name])
        self.assertEqual(ps.status(self.project)['git']['phase'],'waiting_files')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),self.base_commit)
        (self.cloud/name).write_text('committed change\n')
        controller.follow_git(history.describe(self.cloud),'fixture-lease',unresolved=['tests/check.py'])
        self.assertEqual(ps.status(self.project)['git']['phase'],'synced')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)

    def test_git_rechecks_content_after_failed_alignment_with_same_dirty_flags(self):
        name='src/value.txt'
        target=self.commit(self.local,'front commit',name,'committed change\n')
        overlay='synchronized later edit\n'
        (self.local/name).write_text(overlay)
        (wb.baseline_path(self.project)/name).write_text(overlay)
        (self.cloud/name).write_text('cloud still differs\n')
        history.exchange(self.project,history.prepare(self.project,history.describe(self.cloud)))
        controller=self.coordinator()
        with patch.object(ps.time,'monotonic',return_value=100) as clock:
            cloud=history.describe(self.cloud)
            controller.follow_git(cloud,'fixture-lease')
            self.assertEqual(ps.status(self.project)['git']['phase'],'attention')
            (self.cloud/name).write_text(overlay)
            self.assertEqual(history.describe(self.cloud),cloud)
            clock.return_value=119
            controller.follow_git(cloud,'fixture-lease')
            self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),self.base_commit)
            clock.return_value=120
            controller.follow_git(cloud,'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        self.assertEqual((self.cloud/name).read_text(),overlay)

    def test_manual_alignment_requires_current_source_and_destination_to_match_baseline(self):
        target=self.commit(self.local,'source commit','src/value.txt','committed change\n')
        overlay='already synchronized later edit\n'
        (wb.baseline_path(self.project)/'src/value.txt').write_text(overlay)
        unchanged = 'local'
        for local,cloud in ((unchanged,unchanged),(overlay,'new cloud edit\n'),('new local edit\n',overlay),(overlay,overlay)):
            with self.subTest(local=local,cloud=cloud):
                (wb.baseline_path(self.project)/'src/value.txt').write_text(unchanged if local==unchanged else overlay)
                (self.local/'src/value.txt').write_text(local)
                (self.cloud/'src/value.txt').write_text(cloud)
                result=self.act(sync.prepare_git(self.project),'cloud','align')
                expected=local==cloud==overlay
                self.assertEqual(result['ok'],expected,result.get('error'))
                self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target if expected else self.base_commit)
                self.assertEqual((self.cloud/'src/value.txt').read_text(),cloud)

    def test_automatic_git_follows_local_commits_in_cloud_without_rewriting_files(self):
        target=self.commit(self.local,'local commit','src/value.txt','committed locally\n')
        shutil.copyfile(self.local/'src/value.txt',self.cloud/'src/value.txt')
        (self.cloud/'tests/check.py').write_text('uncommitted cloud work\n')
        before=bridge.manifest(self.cloud)
        self.coordinator().follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        self.assertEqual(bridge.manifest(self.cloud),before)
        self.assertEqual(ps.status(self.project)['git']['phase'],'synced')

    def test_automatic_git_still_follows_cloud_commits_locally(self):
        target=self.commit(self.cloud,'cloud commit','src/value.txt','committed remotely\n')
        shutil.copyfile(self.cloud/'src/value.txt',self.local/'src/value.txt')
        self.coordinator().follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),target)

    def test_automatic_git_follows_secondary_branches_without_switching_main(self):
        local = self.fixture.base / 'local-feature'
        cloud = self.fixture.base / 'cloud-feature'
        history.run(self.local, 'worktree', 'add', '-b', 'feature', str(local))
        history.run(self.cloud, 'worktree', 'add', '-b', 'feature', str(cloud))
        history.run(self.local, 'branch', 'parked')
        history.run(self.cloud, 'branch', 'parked')
        feature = self.commit(local, 'feature', 'src/feature.txt', 'feature content\n')
        history.run(self.local, 'branch', 'local-only', 'feature')
        target = self.commit(self.local, 'main change', 'src/main.txt', 'already synchronized\n')
        shutil.copyfile(self.local/'src/main.txt',self.cloud/'src/main.txt')
        self.coordinator().follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), feature)
        self.assertEqual((cloud/'src/feature.txt').read_text(), 'feature content\n')
        self.assertEqual(history.output(self.local, 'rev-parse', 'parked'), self.base_commit)
        self.assertEqual(history.output(self.cloud, 'rev-parse', 'HEAD'), target)
        self.assertEqual(history.output(self.cloud, 'symbolic-ref', '--short', 'HEAD'), 'master')
        self.assertEqual(history.output(self.cloud, 'rev-parse', 'workbench-local/local-only'), feature)
        self.assertNotEqual(history.run(self.cloud, 'show-ref', '--verify', 'refs/heads/local-only', check=False).returncode, 0)

        cloud_commit = self.commit(cloud, 'cloud work', 'src/next.txt', 'next change\n')
        history.run(self.cloud, 'branch', '-f', 'parked', cloud_commit)
        self.coordinator().follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(history.output(self.local, 'rev-parse', 'parked'), cloud_commit)
        self.assertEqual(history.output(local, 'rev-parse', 'HEAD'), cloud_commit)
        self.assertEqual((local/'src/next.txt').read_text(), 'next change\n')
        self.assertFalse((self.local/'src/next.txt').exists())

    def test_automatic_git_keeps_dirty_and_diverged_secondary_branches(self):
        local = self.fixture.base / 'local-feature'
        cloud = self.fixture.base / 'cloud-feature'
        history.run(self.local, 'worktree', 'add', '-b', 'feature', str(local))
        history.run(self.cloud, 'worktree', 'add', '-b', 'feature', str(cloud))
        first = self.commit(local, 'feature', 'src/feature.txt', 'committed feature\n')
        (cloud/'src/feature.txt').write_text('private untracked file\n')
        controller = self.coordinator()
        controller.follow_git(history.describe(self.cloud))
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), self.base_commit)
        controller.follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(ps.status(self.project)['git']['branches'][0]['phase'], 'waiting')
        self.assertEqual((cloud/'src/feature.txt').read_text(), 'private untracked file\n')
        (self.cloud/'.git/info/exclude').write_text('src/feature.txt\n')
        controller.branch_retry_at -= 21
        controller.follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), self.base_commit)
        self.assertEqual((cloud/'src/feature.txt').read_text(), 'private untracked file\n')
        (cloud/'src/feature.txt').unlink()
        controller.branch_retry_at -= 21
        controller.follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), first)

        left = self.commit(local, 'independent local change', 'src/local.txt', 'left\n')
        right = self.commit(cloud, 'independent cloud change', 'src/cloud.txt', 'right\n')
        controller.follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertEqual(ps.status(self.project)['git']['branches'][0]['phase'], 'diverged')
        self.assertEqual(history.output(local, 'rev-parse', 'HEAD'), left)
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), right)

    def test_linked_git_sync_leaves_changed_submodule_for_data_sync(self):
        cloud = self.fixture.base / 'cloud-feature'
        history.run(self.local, 'branch', 'feature')
        history.run(self.cloud, 'worktree', 'add', '-b', 'feature', str(cloud))
        local = self.fixture.base / 'local-feature'
        history.run(self.local, 'worktree', 'add', str(local), 'feature')
        history.run(local, 'update-index', '--add', '--cacheinfo', '160000,' + self.base_commit + ',fixed-data')
        history.run(local, 'commit', '-m', 'register submodule revision')
        self.coordinator().follow_git(history.describe(self.cloud), 'fixture-lease')
        self.assertIn('子模块版本有变化', ps.status(self.project)['git']['branches'][0]['text'])
        self.assertEqual(history.output(cloud, 'rev-parse', 'HEAD'), self.base_commit)

    def test_git_status_during_active_turn_is_read_only_and_does_not_suppress_later_follow(self):
        target=self.commit(self.local,'local commit','src/value.txt','local commit\n')
        shutil.copyfile(self.local/'src/value.txt',self.cloud/'src/value.txt')
        controller=self.coordinator();controller.follow_git(history.describe(self.cloud))
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),self.base_commit)
        self.assertFalse(history.describe(self.cloud)['imports'])
        self.assertEqual(ps.status(self.project)['git']['relation'],'local_ahead')
        self.assertIn('等待当前回复结束',ps.status(self.project)['git']['text'])
        controller.follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)

    def test_automatic_git_keeps_unsynced_work_staged_changes_and_diverged_heads(self):
        original=self.base_commit
        self.commit(self.local,'local commit','src/value.txt','committed locally\n')
        controller=self.coordinator();controller.follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),original)
        self.assertIn('尚未与目标提交一致',ps.status(self.project)['git']['text'])
        (self.cloud/'src/value.txt').write_text('independent staged version\n');history.run(self.cloud,'add','src/value.txt')
        shutil.copyfile(self.local/'src/value.txt',self.cloud/'src/value.txt')
        self.assertTrue(history.describe(self.cloud)['staged'])
        controller.follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),original)
        self.assertIn('独立暂存',ps.status(self.project)['git']['text'])
        right=self.commit(self.cloud,'independent cloud commit','src/cloud.txt','new cloud file\n')
        controller.follow_git(history.describe(self.cloud),'fixture-lease')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),right)
        self.assertEqual(ps.status(self.project)['git']['relation'],'diverged')
        self.assertIn('手动',ps.status(self.project)['git']['text'])

    def test_git_only_preview_never_downloads_files_or_replaces_file_decisions(self):
        self.commit(self.cloud,'cloud commit','src/cloud.txt','cloud\n')
        existing=sync.prepare(self.project)
        with patch.object(bridge,'transfer',side_effect=AssertionError('Git preview must not download source')):
            plan=sync.prepare_git(self.project)
            self.assertTrue(plan['history_only']);self.assertEqual(plan['files'],[])
            result=self.act(plan,'local','ff')
        self.assertTrue(result['ok'])
        self.assertEqual(sync.current(self.project)['id'],existing['id'])
        with self.assertRaisesRegex(ValueError,'Git 历史预览'):
            sync.apply(self.project,plan['id'],plan['revision'])

    def test_cloud_history_exchange_preserves_worktree_index_ids_and_origin_then_fast_forwards(self):
        head=self.commit(self.cloud,'cloud change','src/value.txt','cloud\n')
        config=(self.local/'.git/config').read_bytes();index=history.run(self.local,'ls-files','--stage','-z').stdout
        plan=sync.prepare(self.project)
        self.assertEqual(plan['git']['relation'],'cloud_ahead');self.assertEqual(plan['git']['cloud_ahead'],1)
        self.assertEqual(plan['git']['cloud_commits'][0]['subject'],'cloud change')
        self.assertNotEqual(history.run(self.local,'cat-file','-e',head,check=False).returncode,0)
        exchanged=self.act(plan,'local','exchange')['plan']
        self.assertEqual(history.output(self.local,'rev-parse','workbench-cloud/master'),head)
        self.assertEqual(history.output(self.cloud,'rev-parse','workbench-local/master'),self.base_commit)
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual((self.local/'src/value.txt').read_text(),'local')
        self.assertEqual(history.run(self.local,'ls-files','--stage','-z').stdout,index)
        self.assertEqual((self.local/'.git/config').read_bytes(),config)
        self.assertEqual(history.run(self.local,'cat-file','commit',head).stdout,history.run(self.cloud,'cat-file','commit',head).stdout)
        plan=sync.prepare(self.project)
        self.assertTrue(plan['git']['exchanged']);self.assertEqual(self.network_fetches,1)
        result=self.act(plan,'local','ff');self.assertTrue(result['ok']);self.assertEqual(result['plan']['status'],'git_changed')
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),head)
        self.assertEqual((self.local/'src/value.txt').read_text(),'cloud\n')
        self.assertEqual(sync.prepare(self.project)['git']['relation'],'equal')

    def test_file_apply_also_exchanges_history_without_moving_branches(self):
        head=self.commit(self.cloud,'cloud change','src/value.txt','cloud\n')
        plan=sync.prepare(self.project);applied=sync.apply(self.project,plan['id'],plan['revision'])
        self.assertTrue(applied['git']['exchanged'])
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual(history.output(self.local,'rev-parse','workbench-cloud/master'),head)
        self.assertEqual((self.local/'src/value.txt').read_text(),'cloud\n')

    def test_native_merge_preserves_both_parents_then_cloud_can_fast_forward(self):
        left=self.commit(self.local,'local change','src/local.txt','local\n')
        right=self.commit(self.cloud,'cloud change','src/cloud.txt','cloud\n')
        plan=sync.prepare(self.project);self.assertEqual(plan['git']['relation'],'diverged')
        result=self.act(plan,'local','merge');self.assertTrue(result['ok'])
        merged=history.output(self.local,'rev-parse','HEAD')
        self.assertEqual(history.output(self.local,'show','-s','--format=%P','HEAD').split(),[left,right])
        plan=sync.prepare(self.project);self.assertEqual(plan['git']['relation'],'local_ahead')
        result=self.act(plan,'cloud','ff');self.assertTrue(result['ok'])
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),merged)
        self.assertTrue((self.cloud/'src/local.txt').is_file());self.assertTrue((self.cloud/'src/cloud.txt').is_file())

    def test_conflicts_use_native_merge_state_and_can_abort_or_continue(self):
        left=self.commit(self.local,'left','src/value.txt','left\n')
        right=self.commit(self.cloud,'right','src/value.txt','right\n')
        result=self.act(sync.prepare(self.project),'local','merge')
        self.assertFalse(result['ok']);self.assertTrue(result['conflicted'])
        self.assertEqual(history.describe(self.local)['conflicts'],['src/value.txt'])
        self.assertTrue(self.act(sync.prepare(self.project),'local','abort')['ok'])
        self.assertEqual((self.local/'src/value.txt').read_text(),'left\n')
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),left)
        self.act(sync.prepare(self.project),'local','merge')
        (self.local/'src/value.txt').write_text('resolved\n');history.run(self.local,'add','src/value.txt')
        plan=sync.prepare(self.project);self.assertEqual(plan['git']['local']['conflicts'],[])
        result=self.act(plan,'local','continue');self.assertTrue(result['ok'])
        self.assertEqual(history.output(self.local,'show','-s','--format=%P','HEAD').split(),[left,right])

    def test_dirty_worktree_is_preserved_when_native_git_refuses_fast_forward(self):
        self.commit(self.cloud,'cloud','src/value.txt','cloud\n')
        (self.local/'src/value.txt').write_text('private unstaged draft\n')
        before=history.run(self.local,'ls-files','--stage','-z').stdout
        result=self.act(sync.prepare(self.project),'local','ff')
        self.assertFalse(result['ok']);self.assertIn('overwritten',result['error'])
        self.assertEqual((self.local/'src/value.txt').read_text(),'private unstaged draft\n')
        self.assertEqual(history.run(self.local,'ls-files','--stage','-z').stdout,before)
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)

    def test_manual_merge_preserves_ignored_working_files(self):
        self.commit(self.cloud, 'add generated file', 'build.txt', 'upstream\n')
        (self.local / '.git/info/exclude').write_text('build.txt\n')
        (self.local / 'build.txt').write_text('local build\n')
        for action in ('ff', 'merge'):
            with self.subTest(action=action):
                result = self.act(sync.prepare_git(self.project), 'local', action)
                self.assertFalse(result['ok'])
                self.assertEqual((self.local / 'build.txt').read_text(), 'local build\n')
                self.assertEqual(history.output(self.local, 'rev-parse', 'HEAD'), self.base_commit)

    def test_branches_and_annotated_tags_preserve_conflicting_tag_versions(self):
        remote=self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        history.run(self.cloud,'branch','feature/cloud',remote)
        history.run(self.local,'tag','-a','same','-m','local tag')
        history.run(self.cloud,'tag','-a','same','-m','cloud tag')
        history.run(self.cloud,'tag','-a','new-cloud-tag','-m','new tag')
        a=history.output(self.local,'rev-parse','refs/tags/same');b=history.output(self.cloud,'rev-parse','refs/tags/same')
        plan=sync.prepare(self.project);self.assertEqual(plan['git']['tag_conflicts'],['same'])
        result=self.act(plan,'local','exchange')
        self.act(result['plan'],'local','exchange')
        self.assertEqual(history.output(self.local,'rev-parse','workbench-cloud/feature/cloud'),remote)
        self.assertEqual(history.output(self.local,'rev-parse','refs/tags/same'),a)
        self.assertEqual(history.output(self.cloud,'rev-parse','refs/tags/same'),b)
        self.assertEqual(history.output(self.local,'rev-parse','refs/workbench/cloud-tags/same'),b)
        self.assertEqual(history.output(self.cloud,'rev-parse','refs/workbench/local-tags/same'),a)
        self.assertEqual(history.output(self.local,'rev-parse','refs/tags/new-cloud-tag'),history.output(self.cloud,'rev-parse','refs/tags/new-cloud-tag'))
        self.assertTrue(sync.prepare(self.project)['git']['exchanged'])

    def test_changed_git_head_invalidates_preview_even_when_files_do_not_change(self):
        self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n');plan=sync.prepare(self.project)
        self.commit(self.cloud,'empty subsequent commit')
        with self.assertRaisesRegex(ValueError,'Git 状态'):sync.apply(self.project,plan['id'],plan['revision'])
        self.assertFalse((self.local/'src/cloud.txt').exists())
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)

    def test_history_only_exchange_preserves_staged_and_unstaged_changes(self):
        self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        (self.local/'src/value.txt').write_text('staged\n');history.run(self.local,'add','src/value.txt')
        (self.local/'src/value.txt').write_text('unstaged\n')
        index=history.run(self.local,'ls-files','--stage','-z').stdout
        self.act(sync.prepare(self.project),'local','exchange')
        self.assertEqual(history.run(self.local,'ls-files','--stage','-z').stdout,index)
        self.assertEqual((self.local/'src/value.txt').read_text(),'unstaged\n')

    def test_git_transport_failure_keeps_file_preview_with_head_consistency_checks(self):
        self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        with patch.object(history,'fetch_side',side_effect=RuntimeError('network unavailable')):
            plan=sync.prepare(self.project)
        self.assertFalse(plan['git']['ready']);self.assertIn('network unavailable',plan['git']['error'])
        sync.apply(self.project,plan['id'],plan['revision'],include_git=False)
        self.assertEqual((self.local/'src/cloud.txt').read_text(),'cloud\n')

    def test_context_import_preserves_existing_conflicting_tags_and_ignores_imported_ref_signature(self):
        self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        history.run(self.local,'tag','-a','same','-m','local tag');history.run(self.cloud,'tag','-a','same','-m','cloud tag')
        local_tag=history.output(self.local,'rev-parse','refs/tags/same');cloud_tag=history.output(self.cloud,'rev-parse','refs/tags/same')
        metadata,bundle=project_context.export_git(str(self.local),self.fixture.base)
        control=self.fixture.base/'context-control';control.mkdir();bundle.rename(control/'project.bundle')
        with patch.object(remote_session,'session_paths',return_value=(self.fixture.base,self.cloud,control)):
            remote_session.dispatch({'root':'fixture','op':'git_context',**metadata})
        self.assertEqual(history.output(self.cloud,'rev-parse','refs/tags/same'),cloud_tag)
        self.assertEqual(history.output(self.cloud,'rev-parse','refs/workbench/context-tags/same'),local_tag)
        history.run(self.local,'update-ref','refs/remotes/workbench-cloud/test',self.base_commit)
        known={**metadata,'git':True}
        after,bundle=project_context.export_git(str(self.local),self.fixture.base,known)
        self.assertIsNone(bundle);self.assertEqual(after['source_signature'],metadata['source_signature'])

    def test_context_round_trip_preserves_exact_ref_names_and_upgrades_legacy_receipts(self):
        branch = 'topic\u2028name'
        tag = 'version\u00a0'
        history.run(self.local, 'branch', '-m', branch)
        history.run(self.local, 'tag', branch)
        history.run(self.local, 'tag', tag)
        self.assertEqual(history.describe(self.local)['branch'], branch)
        legacy = {'git': True, 'head': self.base_commit, 'branch': branch}
        metadata, bundle = project_context.export_git(self.local, self.fixture.base, legacy)
        self.assertIsNotNone(bundle)
        project = self.fixture.base / 'fresh-receiver'
        project.mkdir()
        control = self.fixture.base / 'context-control'
        control.mkdir()
        bundle.rename(control / 'project.bundle')
        with patch.object(remote_session, 'session_paths', return_value=(self.fixture.base, project, control)):
            receipt = remote_session.dispatch({'root': 'fixture', 'op': 'git_context', **metadata})
        self.assertEqual(receipt['branch'], branch)
        self.assertEqual(history.output(project, 'symbolic-ref', 'HEAD'), 'refs/heads/' + branch)
        self.assertEqual(history.output(project, 'rev-parse', 'refs/tags/' + tag), self.base_commit)
        self.assertEqual(history.output(project, 'rev-parse', 'refs/workbench/context-tags/' + tag), self.base_commit)

    def test_context_incremental_bundle_and_missing_receiver_base_retry(self):
        control = self.fixture.base / 'context-control'
        control.mkdir()
        requests = []
        def remote(project, op, **values):
            self.assertIn(op, ('git_context', 'git_context_status'))
            if op == 'git_context':
                requests.append(values)
            with patch.object(remote_session, 'session_paths', return_value=(self.fixture.base,self.cloud,control)):
                return remote_session.dispatch({'root':'fixture','op':op,**values})

        def transfer(source, destination, host, **options):
            self.assertTrue(destination.endswith('/control/project.bundle'), destination)
            shutil.copyfile(source, control / 'project.bundle')

        cloud_head = self.commit(self.cloud,'cloud diverged','src/value.txt','cloud edit\n')
        history.run(self.cloud,'config','fetch.prune','false')
        (self.cloud/'src/value.txt').write_text('uncommitted cloud edit')
        history.run(self.cloud,'add','src/value.txt')
        index = history.run(self.cloud,'ls-files','--stage','-z').stdout
        history.run(self.local,'branch','prior',self.base_commit)
        history.run(self.local,'tag','prior',self.base_commit)
        with patch.object(wb,'rpc',side_effect=remote), patch.object(bridge,'transfer',side_effect=transfer):
            wb.sync_context(self.project)
            target = self.commit(self.local,'next','src/value.txt','next\n')
            received = wb.sync_context(self.project)
            self.assertEqual(received['head'],cloud_head)
            self.assertEqual(received['received_head'],target)
            self.assertEqual([r.get('prerequisite') for r in requests],[None,self.base_commit])
            self.assertEqual(requests[-1]['omitted_refs']['refs/heads/prior'],self.base_commit)
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/remotes/workbench/master'),target)
            self.assertEqual(history.run(self.cloud,'ls-files','--stage','-z').stdout,index)
            self.assertEqual((self.cloud/'src/value.txt').read_text(),'uncommitted cloud edit')

            history.run(self.cloud,'update-ref','-d','refs/remotes/workbench/prior')
            previous = target
            target = self.commit(self.local,'new revision with old branch')
            wb.sync_context(self.project)
            self.assertEqual([r.get('prerequisite') for r in requests[-2:]],[previous,None])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/remotes/workbench/prior'),self.base_commit)

            history.run(self.cloud,'config','fetch.prune','true')
            previous = target
            target = self.commit(self.local,'keep older branch with pruning enabled')
            wb.sync_context(self.project)
            self.assertEqual([r.get('prerequisite') for r in requests[-2:]],[previous,None])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/remotes/workbench/prior'),self.base_commit)
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/workbench/context-tags/prior'),self.base_commit)

            # A retained receipt is only a hint: use a full bundle when the
            # destination now has unrelated history and the prerequisite is gone.
            (self.cloud/'.git').rename(self.fixture.base/'previous-cloud-git')
            history.run(self.cloud,'init','-q','-b','unrelated')
            history.run(self.cloud,'config','user.name','Cloud')
            history.run(self.cloud,'config','user.email','cloud@example.invalid')
            unrelated = self.commit(self.cloud,'fresh repository')
            self.commit(self.local,'next after reset')
            received = wb.sync_context(self.project)
            self.assertEqual(received['head'],unrelated)
            self.assertEqual([r.get('prerequisite') for r in requests[-2:]],[target,None])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/remotes/workbench/master'),
                             received['received_head'])

            # Changes to refs alone and backwards HEAD moves remain exportable.
            history.run(self.local,'tag','older',self.base_commit)
            wb.sync_context(self.project)
            self.assertNotIn('prerequisite',requests[-1])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/tags/older'),self.base_commit)
            history.run(self.local,'reset','--mixed',target)
            wb.sync_context(self.project)
            self.assertNotIn('prerequisite',requests[-1])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/remotes/workbench/master'),target)

            # An explicit sync checks the receiver even when the source is unchanged.
            count = len(requests)
            new_cloud_head = self.commit(self.cloud, 'local cloud progress')
            self.assertEqual(wb.sync_context(self.project)['head'], new_cloud_head)
            self.assertEqual(len(requests), count)
            history.run(self.cloud,'update-ref','-d','refs/workbench/context-tags/prior')
            wb.sync_context(self.project)
            self.assertEqual(len(requests), count + 1)
            self.assertNotIn('prerequisite', requests[-1])
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/workbench/context-tags/prior'), self.base_commit)
            self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'), new_cloud_head)

            shutil.rmtree(self.cloud / '.git')
            (self.cloud / 'src/value.txt').write_text('independent working copy')
            received = wb.sync_context(self.project)
            self.assertEqual(received['head'], target)
            self.assertEqual(len(requests), count + 2)
            self.assertEqual(history.output(self.cloud,'rev-parse','refs/tags/prior'), self.base_commit)
            self.assertEqual((self.cloud / 'src/value.txt').read_text(), 'independent working copy')

    def test_context_initializes_missing_repository_and_preserves_unborn_repositories(self):
        control = self.fixture.base / 'context-control'
        control.mkdir()
        source = history.describe(self.local)
        cloud_head = self.commit(self.cloud, 'private cloud history')
        for kind in ('missing', 'empty', 'staged', 'orphan'):
            with self.subTest(kind=kind):
                destination = self.fixture.base / kind
                destination.mkdir()
                if kind != 'missing':
                    history.run(destination, 'init', '-b', 'draft')
                if kind == 'staged':
                    (destination / 'private').write_text('staged first commit')
                    history.run(destination, 'add', 'private')
                if kind == 'orphan':
                    history.run(destination, 'fetch', str(self.cloud), 'HEAD:refs/heads/master')
                index = history.run(destination, 'ls-files', '--stage', '-z').stdout if kind != 'missing' else None
                metadata, bundle = project_context.export_git(self.local, self.fixture.base)
                bundle.rename(control / 'project.bundle')
                with patch.object(remote_session, 'session_paths', return_value=(self.fixture.base,destination,control)):
                    receipt = remote_session.dispatch({'root':'fixture','op':'git_context',**metadata})
                    status = remote_session.dispatch({'root':'fixture','op':'git_context_status',
                                                      'head':source['head'],'refs':source['refs']})
                    self.assertEqual(status['received_head'], self.base_commit)
                if kind == 'missing':
                    self.assertEqual(receipt['head'], self.base_commit)
                else:
                    self.assertIsNone(receipt['head'])
                    self.assertIsNone(status['head'])
                    self.assertEqual(receipt['branch'], 'draft')
                    self.assertEqual(history.run(destination, 'ls-files', '--stage', '-z').stdout, index)
                if kind == 'orphan':
                    self.assertEqual(history.output(destination, 'rev-parse', 'refs/heads/master'), cloud_head)

    def test_context_initialization_retries_and_respects_a_concurrent_repository(self):
        control = self.fixture.base / 'context-control'
        project = self.fixture.base / 'fresh-target'
        project.mkdir()
        control.mkdir()
        metadata, bundle = project_context.export_git(self.local, self.fixture.base)
        bundle.rename(control / 'project.bundle')
        request = {'root':'fixture','op':'git_context',**metadata}
        original_run = subprocess.run
        def interrupt_publish(args, **kwargs):
            if 'update-ref' in args:
                raise OSError('interrupted init')
            return original_run(args, **kwargs)
        rename = Path.rename
        def concurrent_init(source, destination):
            if destination == project / '.git':
                history.run(project, 'init', '-b', 'cloud')
                (project / 'staged.txt').write_text('independent staged content')
                history.run(project, 'add', 'staged.txt')
            return rename(source, destination)
        with patch.object(remote_session, 'session_paths', return_value=(self.fixture.base,project,control)):
            with patch.object(subprocess, 'run', side_effect=interrupt_publish):
                with self.assertRaisesRegex(OSError, 'interrupted init'):
                    remote_session.dispatch(request)
            self.assertFalse((project / '.git').exists())
            self.assertFalse(list(control.glob('.wevia-context-*')))
            with patch.object(Path, 'rename', concurrent_init):
                receipt = remote_session.dispatch(request)
        self.assertIsNone(receipt['head'])
        self.assertEqual(receipt['branch'], 'cloud')
        self.assertEqual(history.output(project, 'ls-files'), 'staged.txt')
        self.assertEqual(history.output(project, 'rev-parse', 'refs/remotes/workbench/master'), self.base_commit)
        self.assertFalse(list(control.glob('.wevia-context-*')))

    def test_context_refuses_symbolic_destinations_without_moving_cloud_branches(self):
        control = self.fixture.base / 'context-control'
        control.mkdir()
        self.commit(self.local, 'updated source')
        ref = 'refs/remotes/workbench/master'
        history.run(self.cloud, 'symbolic-ref', ref, 'refs/heads/master')
        metadata, bundle = project_context.export_git(self.local, self.fixture.base)
        bundle.rename(control / 'project.bundle')
        with patch.object(remote_session, 'session_paths', return_value=(self.fixture.base,self.cloud,control)):
            with self.assertRaisesRegex(ValueError, '符号引用'):
                remote_session.dispatch({'root':'fixture','op':'git_context',**metadata})
        self.assertEqual(history.output(self.cloud, 'rev-parse', 'HEAD'), self.base_commit)
        self.assertEqual(history.output(self.cloud, 'symbolic-ref', ref), 'refs/heads/master')

    def test_context_export_rejects_changed_head_while_creating_bundle(self):
        run = subprocess.run
        def move_head(args, **options):
            if 'bundle' in args and 'create' in args:
                self.commit(self.local,'concurrent change')
            return run(args,**options)
        with patch.object(subprocess,'run',side_effect=move_head):
            with self.assertRaisesRegex(ValueError,'引用在打包期间发生变化'):
                project_context.export_git(self.local,self.fixture.base)
        self.assertFalse(list(self.fixture.base.glob('git-*.bundle')))

    def test_import_destination_symrefs_never_move_their_underlying_branches(self):
        self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        for side,repo,prefix in (('local',self.local,'workbench-cloud'),('cloud',self.cloud,'workbench-local')):
            with self.subTest(side=side):
                ref='refs/remotes/'+prefix+'/master'
                history.run(repo,'symbolic-ref',ref,'refs/heads/master')
                before=history.output(repo,'rev-parse','HEAD');index=history.run(repo,'ls-files','--stage','-z').stdout
                with self.assertRaisesRegex(ValueError,'符号引用'):self.act(sync.prepare(self.project),'local','exchange')
                self.assertEqual(history.output(repo,'rev-parse','HEAD'),before)
                self.assertEqual(history.run(repo,'ls-files','--stage','-z').stdout,index)
                history.run(repo,'symbolic-ref','--delete',ref)

    def test_history_can_initialize_missing_git_metadata_without_touching_files(self):
        shutil.rmtree(self.cloud/'.git')
        before=bridge.manifest(self.cloud)
        plan=sync.prepare(self.project);self.assertEqual(plan['git']['relation'],'local_only')
        result=self.act(plan,'local','exchange');self.assertTrue(result['ok'])
        self.assertIsNone(history.describe(self.cloud)['head'])
        self.assertEqual(history.output(self.cloud,'rev-parse','workbench-local/master'),self.base_commit)
        self.assertEqual(bridge.manifest(self.cloud),before)

    def test_native_merge_hooks_are_honored(self):
        self.commit(self.local,'local','src/local.txt','local\n');self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n')
        hook=self.local/'.git/hooks/pre-merge-commit'
        hook.write_text('#!/bin/sh\nprintf honored > .git/hook-observed\n');hook.chmod(0o755)
        self.assertTrue(self.act(sync.prepare(self.project),'local','merge')['ok'])
        self.assertEqual((self.local/'.git/hook-observed').read_text(),'honored')

    def test_batch_alignment_keeps_git_filters_and_literal_paths(self):
        (self.local / '.gitattributes').write_text('*.txt text eol=lf\n')
        before = self.commit(self.local, 'configure line endings')
        names = ['-leading-dash.txt', '中文 路径.txt']
        if sys.platform != 'win32':
            names.append('quote"slash\\line\nbreak.txt')
        for name in names:
            (self.local / name).write_bytes(b'line\r\n')
        target = self.commit(self.local, 'add text files')
        history.run(self.local, 'reset', '--mixed', before)
        state = {'head': before}
        with patch.object(history, 'run', wraps=history.run) as commands:
            self.assertEqual(history.check_synced_files(self.local, state, target), len(names))
            hashes = [call.args for call in commands.call_args_list if call.args[1] == 'hash-object']
            self.assertEqual(hashes, [(self.local, 'hash-object', '--stdin-paths')])
        (self.local / names[0]).write_bytes(b'independent change')
        with self.assertRaisesRegex(ValueError, 'leading-dash'):
            history.check_synced_files(self.local, state, target)

    def test_alignment_checks_missing_gitlink_even_if_diff_ignores_submodules(self):
        history.run(self.local, 'update-index', '--add', '--cacheinfo', '160000,' + self.base_commit + ',module')
        history.run(self.local, 'commit', '-m', 'add submodule')
        target = history.output(self.local, 'rev-parse', 'HEAD')
        history.run(self.local, 'reset', '--mixed', self.base_commit)
        history.run(self.local, 'config', 'diff.ignoreSubmodules', 'all')
        self.assertEqual(history.changed_paths(self.local, self.base_commit, target), [b'module'])
        state = history.describe(self.local)
        with self.assertRaisesRegex(ValueError, 'module'):
            history.action(self.local, 'align', state, target)
        self.assertEqual(history.describe(self.local), state)

    def test_alignment_rejects_path_under_redirected_worktree_directory(self):
        target = self.commit(self.local, 'new source', 'src/new.txt', 'target content')
        history.run(self.local, 'reset', '--mixed', self.base_commit)
        (self.local / 'src').rename(self.local / 'other-directory')
        (self.local / 'src').symlink_to('other-directory', target_is_directory=True)
        state = history.describe(self.local)
        with self.assertRaisesRegex(ValueError, 'src/new.txt'):
            history.action(self.local, 'align', state, target)
        self.assertEqual(history.describe(self.local), state)

    def test_align_after_file_sync_advances_history_without_touching_worktree(self):
        (self.cloud/'tests/check.py').unlink()
        self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        head=self.commit(self.cloud,'cloud new file','src/new.txt','new\n')
        (self.local/'private-draft.txt').write_text('keep this draft\n')
        plan=sync.prepare(self.project);sync.apply(self.project,plan['id'],plan['revision'])
        before=bridge.manifest(self.local)
        refused=self.act(sync.prepare(self.project),'local','ff')
        self.assertFalse(refused['ok'])
        aligned=self.act(sync.prepare(self.project),'local','align')
        self.assertTrue(aligned['ok']);self.assertEqual(history.output(self.local,'rev-parse','HEAD'),head)
        self.assertEqual(bridge.manifest(self.local),before)
        self.assertEqual(history.output(self.local,'diff','--cached','--stat'),'')
        self.assertEqual(history.output(self.local,'diff','--stat'),'')
        self.assertIn('private-draft.txt',history.output(self.local,'status','--short'))
        self.assertIn('只推进当前分支和索引',aligned['output'])

    def test_align_keeps_unrelated_tracked_worktree_edits(self):
        self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        plan=sync.prepare(self.project);sync.apply(self.project,plan['id'],plan['revision'])
        (self.local/'tests/check.py').write_text('unrelated local draft\n')
        before=bridge.manifest(self.local)
        result=self.act(sync.prepare(self.project),'local','align')
        self.assertTrue(result['ok']);self.assertEqual(bridge.manifest(self.local),before)
        self.assertEqual(history.output(self.local,'diff','--name-only'),'tests/check.py')

    def test_align_rejects_unsynced_work_but_consumes_staging_already_in_target(self):
        target=self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        (self.local/'src/value.txt').write_text('private newer draft\n')
        before=bridge.manifest(self.local)
        result=self.act(sync.prepare(self.project),'local','align')
        self.assertFalse(result['ok']);self.assertIn('尚未与目标提交一致',result['error'])
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual(bridge.manifest(self.local),before)
        (self.local/'src/value.txt').write_text('cloud\n');history.run(self.local,'add','src/value.txt')
        result=self.act(sync.prepare(self.project),'local','align')
        self.assertTrue(result['ok']);self.assertEqual(history.output(self.local,'rev-parse','HEAD'),target)
        self.assertEqual(history.output(self.local,'diff','--cached','--stat'),'')

    def test_align_recognizes_move_staged_before_source_commit_edited_its_content(self):
        history.run(self.local,'mv','src/value.txt','src/archived.txt')
        target=self.commit(self.local,'move and edit','src/archived.txt','updated after move\n')
        history.run(self.cloud,'mv','src/value.txt','src/archived.txt')
        shutil.copyfile(self.local/'src/archived.txt',self.cloud/'src/archived.txt')
        before=bridge.manifest(self.cloud)
        result=self.act(sync.prepare_git(self.project),'cloud','align')
        self.assertTrue(result['ok']);self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        self.assertEqual(history.output(self.cloud,'status','--porcelain'),'')
        self.assertEqual(bridge.manifest(self.cloud),before)

    def test_align_recognizes_intermediate_version_already_in_incoming_history(self):
        self.commit(self.local,'intermediate','src/value.txt','intermediate\n')
        (self.cloud/'src/value.txt').write_text('intermediate\n');history.run(self.cloud,'add','src/value.txt')
        target=self.commit(self.local,'latest','src/value.txt','latest\n')
        shutil.copyfile(self.local/'src/value.txt',self.cloud/'src/value.txt')
        result=self.act(sync.prepare_git(self.project),'cloud','align')
        self.assertTrue(result['ok']);self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        self.assertEqual(history.output(self.cloud,'status','--porcelain'),'')

    def test_align_keeps_independent_partial_staging_outside_incoming_changes(self):
        target=self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        self.commit(self.cloud,'new file','src/new.txt','new\n');target=history.output(self.cloud,'rev-parse','HEAD')
        shutil.copyfile(self.cloud/'src/value.txt',self.local/'src/value.txt');history.run(self.local,'add','src/value.txt')
        shutil.copyfile(self.cloud/'src/new.txt',self.local/'src/new.txt')
        (self.local/'tests/check.py').write_text('keep staged version\n');history.run(self.local,'add','tests/check.py')
        (self.local/'tests/check.py').write_text('keep unstaged version\n')
        before=bridge.manifest(self.local)
        result=self.act(sync.prepare_git(self.project),'local','align')
        self.assertTrue(result['ok']);self.assertEqual(history.output(self.local,'rev-parse','HEAD'),target)
        self.assertEqual(history.output(self.local,'show',':tests/check.py'),'keep staged version')
        self.assertEqual(history.output(self.local,'diff','--cached','--name-only'),'tests/check.py')
        self.assertEqual(bridge.manifest(self.local),before)

    def test_align_never_discards_unique_staging_even_when_worktree_matches_target(self):
        self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        (self.local/'src/value.txt').write_text('unique staged data\n');history.run(self.local,'add','src/value.txt')
        shutil.copyfile(self.cloud/'src/value.txt',self.local/'src/value.txt')
        index=history.run(self.local,'ls-files','--stage','-z').stdout;before=bridge.manifest(self.local)
        result=self.act(sync.prepare_git(self.project),'local','align')
        self.assertFalse(result['ok']);self.assertIn('独立暂存版本',result['error'])
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual(history.run(self.local,'ls-files','--stage','-z').stdout,index)
        self.assertEqual(history.output(self.local,'show',':src/value.txt'),'unique staged data')
        self.assertEqual(bridge.manifest(self.local),before)

    def prepared_direct_alignment(self):
        target=self.commit(self.cloud,'cloud update','src/value.txt','cloud\n')
        self.act(sync.prepare_git(self.project),'local','exchange')
        shutil.copyfile(self.cloud/'src/value.txt',self.local/'src/value.txt')
        return target,history.describe(self.local)

    def prepare_data_submodule(self):
        source=self.local/'data';source.mkdir()
        history.run(source,'init','-q');history.run(source,'config','user.name','Fixture');history.run(source,'config','user.email','fixture@example.invalid')
        old=self.commit(source,'old data','value.json','old data\n')
        history.run(self.local,'update-index','--add','--cacheinfo','160000,'+old+',data')
        base=self.commit(self.local,'data pointer')
        history.run(self.cloud,'fetch',str(self.local),'master');history.run(self.cloud,'reset','--mixed',base)
        (self.cloud/'data').mkdir();(self.cloud/'data/value.json').write_text('old data\n')
        new=self.commit(source,'new data','value.json','new data\n')
        history.run(self.local,'update-index','--cacheinfo','160000,'+new+',data')
        target=self.commit(self.local,'update data pointer')
        self.act(sync.prepare_git(self.project),'local','exchange')
        return base,target,new

    def test_manual_data_update_initializes_plain_copy_and_allows_parent_alignment(self):
        base,target,new=self.prepare_data_submodule()
        plan=sync.prepare_git(self.project)
        self.assertEqual(plan['git']['changed_gitlinks'],['data'])
        with self.assertRaisesRegex(ValueError,'data'):history.check_synced_files(self.cloud,history.describe(self.cloud),target)
        history.update_gitlinks(self.cloud,history.describe(self.cloud),target,str(self.local))
        self.assertEqual(history.output(self.cloud/'data','rev-parse','HEAD'),new)
        self.assertEqual((self.cloud/'data/value.json').read_text(),'new data\n')
        self.assertTrue(history.action(self.cloud,'align',history.describe(self.cloud),target)['ok'])

    def test_manual_data_update_preserves_independently_modified_data(self):
        base,target,new=self.prepare_data_submodule()
        (self.cloud/'data/value.json').write_text('independent modification\n')
        with self.assertRaises(RuntimeError):history.update_gitlinks(self.cloud,history.describe(self.cloud),target,str(self.local))
        self.assertEqual((self.cloud/'data/value.json').read_text(),'independent modification\n')
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),base)

    def test_manual_data_update_can_resume_after_initial_fetch_failed(self):
        base,target,new=self.prepare_data_submodule()
        history.run(self.cloud/'data','init','-q')
        history.update_gitlinks(self.cloud,history.describe(self.cloud),target,str(self.local))
        self.assertEqual(history.output(self.cloud/'data','rev-parse','HEAD'),new)

    def test_manual_data_update_reuses_existing_objects_without_repacking(self):
        base,target,new=self.prepare_data_submodule();state=history.describe(self.cloud)
        locations=history.gitlink_locations(self.cloud,state,target)
        self.assertEqual(locations['items'][0]['path'],'data')
        source=Path(history.output(self.local/'data','rev-parse','--absolute-git-dir'))/'objects'
        destination=Path(locations['items'][0]['git_dir'])/'objects'
        shutil.copytree(source,destination,dirs_exist_ok=True)
        history.update_gitlinks(self.cloud,state,target,None)
        self.assertEqual(history.output(self.cloud/'data','rev-parse','HEAD'),new)
        self.assertTrue(history.action(self.cloud,'align',history.describe(self.cloud),target)['ok'])

    def test_manual_data_action_streams_objects_then_publishes_data_and_parent(self):
        base,target,new=self.prepare_data_submodule();plan=sync.prepare_git(self.project)
        original=subprocess.Popen
        def transport(command,*args,**kwargs):
            if command[:len(bridge.SSH)]==bridge.SSH:command=['sh','-c',command[-1]]
            return original(command,*args,**kwargs)
        with patch.object(subprocess,'Popen',side_effect=transport):result=self.act(plan,'cloud','gitlinks')
        self.assertTrue(result['ok'],result.get('error'))
        self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),target)
        self.assertEqual(history.output(self.cloud/'data','rev-parse','HEAD'),new)
        self.assertEqual((self.cloud/'data/value.json').read_text(),'new data\n')

    def test_interrupted_data_cache_reuses_only_complete_objects(self):
        base,target,new=self.prepare_data_submodule();state=history.describe(self.cloud)
        location=history.gitlink_locations(self.cloud,state,target)['items'][0]
        stage=Path(location['staging']);gitdir=Path(location['git_dir'])
        source=Path(history.output(self.local/'data','rev-parse','--absolute-git-dir'))/'objects'
        files=[p for p in source.glob('*/*') if len(p.parent.name)==2 and p.is_file()][:2]
        for n,file in enumerate(files):
            dest=stage/file.relative_to(source);dest.parent.mkdir(parents=True,exist_ok=True)
            data=file.read_bytes();dest.write_bytes(data if n==0 else data[:len(data)//2])
        history.recover_git_objects(gitdir)
        self.assertTrue((gitdir/'objects'/files[0].relative_to(source)).is_file())
        self.assertFalse((gitdir/'objects'/files[1].relative_to(source)).exists())

    def test_data_transfer_cancellation_preserves_files_and_can_resume(self):
        base,target,new=self.prepare_data_submodule();plan=sync.prepare_git(self.project)
        original=subprocess.Popen
        def transport(command,*args,**kwargs):
            if command[:len(bridge.SSH)]==bridge.SSH:command=['sh','-c',command[-1]]
            return original(command,*args,**kwargs)
        def cancel(stage):
            if stage=='publishing_data':raise sync_tasks.Cancelled('cancelled before checkout')
        with patch.object(subprocess,'Popen',side_effect=transport):
            with self.assertRaises(sync_tasks.Cancelled):sync.git_action(self.project,plan['id'],plan['revision'],'cloud','gitlinks',False,cancel)
            self.assertEqual((self.cloud/'data/value.json').read_text(),'old data\n')
            self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),base)
            result=self.act(sync.prepare_git(self.project),'cloud','gitlinks')
        self.assertTrue(result['ok'],result.get('error'))
        self.assertEqual((self.cloud/'data/value.json').read_text(),'new data\n')

    def test_align_respects_native_index_lock(self):
        target,state=self.prepared_direct_alignment();lock=self.local/'.git/index.lock'
        lock.write_bytes(b'other process owns this lock')
        try:
            with self.assertRaisesRegex(ValueError,'其他进程'):
                history.action(self.local,'align',state,target)
            self.assertEqual(lock.read_bytes(),b'other process owns this lock')
            self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        finally:lock.unlink()

    def test_align_refusal_to_move_head_never_publishes_candidate_index(self):
        target,state=self.prepared_direct_alignment();index=(self.local/'.git/index').read_bytes()
        original=history.run
        def refuse(repo,*args,**values):
            if args[0]=='update-ref':return subprocess.CompletedProcess([],1,b'',b'ref moved concurrently')
            return original(repo,*args,**values)
        with patch.object(history,'run',side_effect=refuse):result=history.action(self.local,'align',state,target)
        self.assertFalse(result['ok']);self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual((self.local/'.git/index').read_bytes(),index)
        self.assertFalse((self.local/'.git/index.lock').exists())

    def test_recovers_staged_index_after_process_exit_between_ref_and_index(self):
        target, state = self.prepared_direct_alignment()
        code = """
import json, os, sys
from pathlib import Path
import git_history as history
repo, target = Path(sys.argv[1]), sys.argv[2]
replace = os.replace
def exit_after_ref(src, dst):
    if Path(dst) == repo / '.git/index':
        os._exit(31)
    replace(src, dst)
history.os.replace = exit_after_ref
history.action(repo, 'align', json.loads(sys.stdin.read()), target)
"""
        result = subprocess.run([sys.executable, '-B', '-c', code, str(self.local), target],
                                input=json.dumps(state), text=True)
        self.assertEqual(result.returncode, 31)
        self.assertEqual(history.describe(self.local)['head'], target)
        self.assertEqual(history.output(self.local, 'diff', '--cached', '--name-only'), '')
        self.assertFalse((self.local / '.git/index.lock').exists())
        self.assertFalse((self.local / '.git/workbench-align.json').exists())

    def test_align_restores_head_if_candidate_index_cannot_be_published(self):
        target,state=self.prepared_direct_alignment();index=(self.local/'.git/index').read_bytes()
        original=history.os.replace
        def fail(source,destination):
            if Path(destination)==self.local/'.git/index':raise OSError('injected index publish failure')
            return original(source,destination)
        with patch.object(history.os,'replace',side_effect=fail):
            with self.assertRaisesRegex(OSError,'injected index'):history.action(self.local,'align',state,target)
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),self.base_commit)
        self.assertEqual((self.local/'.git/index').read_bytes(),index)
        self.assertFalse((self.local/'.git/index.lock').exists())

    def test_align_never_discards_divergent_local_commits(self):
        left=self.commit(self.local,'local commit','src/local.txt','local\n')
        self.commit(self.cloud,'cloud commit','src/cloud.txt','cloud\n')
        result=self.act(sync.prepare(self.project),'local','align')
        self.assertFalse(result['ok']);self.assertIn('不是当前提交的后继',result['error'])
        self.assertEqual(history.output(self.local,'rev-parse','HEAD'),left)

    def test_cloud_align_uses_same_synced_file_checks_and_preserves_files(self):
        head=self.commit(self.local,'local update','src/value.txt','local update\n')
        plan=sync.prepare(self.project);sync.apply(self.project,plan['id'],plan['revision'])
        before=bridge.manifest(self.cloud)
        result=self.act(sync.prepare(self.project),'cloud','align')
        self.assertTrue(result['ok']);self.assertEqual(history.output(self.cloud,'rev-parse','HEAD'),head)
        self.assertEqual(bridge.manifest(self.cloud),before)

    def test_dashboard_git_endpoint_exchanges_and_fast_forwards_native_history(self):
        cloud=self.commit(self.cloud,'cloud','src/cloud.txt','cloud\n');plan=sync.prepare(self.project)
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        server.console_credential='fixture-console-credential'
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1])
        def request(plan,action):
            value={'id':self.project,'plan':plan['id'],'revision':plan['revision'],'side':'local','action':action}
            req=Request(base+'/api/sync-git',data=json.dumps(value).encode(),headers={'Content-Type':'application/json',
                'X-Workspace-Token':ui.CSRF,'Origin':base.replace('http:','https:'),'X-Wevia-Console':server.console_credential})
            with urlopen(req) as response:return json.load(response)
        try:
            result=request(plan,'exchange');self.assertTrue(result['ok']);self.assertTrue(result['plan']['git']['exchanged'])
            result=request(result['plan'],'ff');self.assertTrue(result['ok'])
            self.assertEqual(history.output(self.local,'rev-parse','HEAD'),cloud)
            self.assertEqual(result['plan']['status'],'git_changed')
        finally:server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
