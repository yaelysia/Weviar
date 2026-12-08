"""Skill install compatibility without modifying a real user's home."""
import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import workbench_node as node


class SkillReferenceTest(unittest.TestCase):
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
