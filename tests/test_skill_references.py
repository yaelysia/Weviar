"""Skill install compatibility without modifying a real user's home."""
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import workbench_node as node


class SkillReferenceTest(unittest.TestCase):
    def test_managed_legacy_install_gets_weviar_in_the_same_account(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(Path, 'home', return_value=Path(temp)):
            root = Path(temp)
            state = root / 'node'
            invocation = node.agent_invocation(state)
            current = node.agent_skill_file('codex')
            legacy = current.parent.with_name(node.LEGACY_SKILL_NAME) / 'SKILL.md'
            legacy.parent.mkdir(parents=True)
            legacy_content = f'{node.SKILL_MARKER}\n{invocation} devices\n'
            legacy.write_text(legacy_content, encoding='utf-8')

            self.assertFalse(current.exists())
            node.refresh_agent_skills(root / 'other-node')
            self.assertFalse(current.exists())
            node.refresh_agent_skills(state)
            self.assertEqual([agent for agent, _, _ in node.managed_agent_skills(invocation)], ['codex'])
            self.assertTrue((current.parent / 'references/projects.md').is_file())
            self.assertEqual(legacy.read_text(encoding='utf-8'), legacy_content)

    def test_source_compat_refresh_preflights_and_preserves_personal_files(self):
        with tempfile.TemporaryDirectory() as temp:
            target=Path(temp)/'installed'/'SKILL.md'
            refs=target.parent/'references'
            refs.mkdir(parents=True)
            old=node.SKILL_MARKER+'\nold-command devices\n'
            target.write_text(old,encoding='utf-8')
            custom=refs/'custom.md'
            custom.write_text('personal',encoding='utf-8')
            conflict=refs/'devices.md'
            conflict.write_text('personal conflict',encoding='utf-8')
            with self.assertRaises(ValueError):
                node.write_agent_skill(target,'new-command',old)
            self.assertEqual(target.read_text(encoding='utf-8'),old)
            self.assertEqual(conflict.read_text(encoding='utf-8'),'personal conflict')
            conflict.unlink()
            node.write_agent_skill(target,'new-command',old)
            self.assertEqual(custom.read_text(encoding='utf-8'),'personal')
            for src in (node.SKILL_TEMPLATE.parent/'references').glob('*.md'):
                self.assertEqual((refs/src.name).read_text(encoding='utf-8'),src.read_text(encoding='utf-8'))
            text=target.read_text(encoding='utf-8')
            self.assertIn('new-command devices',text)
            with patch.object(node,'atomic',side_effect=AssertionError('unchanged skill rewritten')):
                node.write_agent_skill(target,'new-command',text)

    def test_incomplete_guide_bundle_cannot_publish_entry(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / 'bundle'
            shutil.copytree(node.SKILL_TEMPLATE.parent, source)
            (source / 'references' / 'terminal.md').unlink()
            target = Path(temp) / 'destination' / 'SKILL.md'
            with patch.object(node, 'SKILL_TEMPLATE', source/'SKILL.md'), self.assertRaisesRegex(ValueError, '参考文件'):
                node.write_agent_skill(target, 'fixture', None)
            self.assertFalse(target.parent.exists())

    @unittest.skipIf(os.name == 'nt', 'Unix symlink fixture')
    def test_personal_reference_links_are_preserved(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target = root / 'skill' / 'SKILL.md'
            refs = target.parent / 'references'
            refs.parent.mkdir()
            outside = root / 'personal'
            outside.mkdir()
            refs.symlink_to(outside, target_is_directory=True)
            with self.assertRaisesRegex(ValueError, '用户链接'):
                node.write_agent_skill(target, 'fixture', None)
            self.assertEqual(list(outside.iterdir()), [])
            refs.unlink()
            refs.mkdir()
            (refs/'devices.md').symlink_to(outside/'missing')
            with self.assertRaisesRegex(ValueError, '用户链接'):
                node.write_agent_skill(target, 'fixture', None)
            self.assertTrue((refs/'devices.md').is_symlink())
            self.assertFalse(target.exists())

    @unittest.skipUnless(os.name == 'nt', 'Windows PowerShell source installer')
    def test_powershell_installs_references_and_preflights_conflicts(self):
        script = r"""
$ErrorActionPreference = 'Stop'
$tokens = $null
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:WEVIA_TEST_NODE, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
foreach ($name in 'Write-AtomicText','Write-AgentSkillFiles') {
    $function = $ast.Find({param($item) $item -is [Management.Automation.Language.FunctionDefinitionAst] -and $item.Name -eq $name},$false)
    Invoke-Expression $function.Extent.Text
}
$utf8 = [Text.UTF8Encoding]::new($false)
$agentSkillMarker = '<!-- Managed by Claude Workbench -->'
Write-AgentSkillFiles $env:WEVIA_TEST_TEMPLATE $env:WEVIA_TEST_DEST 'fixture'
"""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            target = root / 'installed'
            refs = target / 'references'
            refs.mkdir(parents=True)
            (refs / 'storage.md').write_text('personal', encoding='utf-8')
            env = {**os.environ, 'WEVIA_TEST_NODE': str(node.ROOT/'workbench-node.ps1'),
                   'WEVIA_TEST_TEMPLATE': str(node.SKILL_TEMPLATE.parent), 'WEVIA_TEST_DEST': str(target)}
            command = ['powershell.exe','-NoProfile','-NonInteractive','-Command',script]
            self.assertNotEqual(subprocess.run(command, env=env, capture_output=True, timeout=20).returncode, 0)
            self.assertFalse((target/'SKILL.md').exists())
            self.assertEqual(list(refs.iterdir()), [refs/'storage.md'])
            (refs/'storage.md').rename(refs/'personal.md')
            result = subprocess.run(command, env=env, capture_output=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
            self.assertIn('fixture devices', (target/'SKILL.md').read_text(encoding='utf-8-sig'))
            self.assertEqual((refs/'personal.md').read_text(encoding='utf-8-sig'), 'personal')
            for reference in (node.SKILL_TEMPLATE.parent/'references').glob('*.md'):
                self.assertEqual((refs/reference.name).read_text(encoding='utf-8-sig'), reference.read_text(encoding='utf-8'))
